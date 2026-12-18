//! The tantivy keyword side-band.
//!
//! One index directory per tenant at `<root>/<tenant>/index/keyword`. The
//! watermark and analysis identifier live in the commit payload, so content
//! and mark are written atomically. The body is never stored: a hit is a
//! passage address, and the read face fetches the text from current state.
//!
//! The directory's writer lock is held while the index is being changed and
//! at no other time. Which process may change it is not this crate's to
//! say: the tenant's writer does, and when another process becomes the
//! writer it finds the lock free. Any process on the host may search; one
//! that did not make the last commit loads it before it answers.

use std::collections::HashMap;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use engram_contract::{ItemId, Origin, Position, TenantId, Version};
use engram_data::composition::{BackendDeclaration, Capability, Cost, Role};
use engram_data::offset;
use engram_data::ports::Seen;
use engram_data::{
    Candidate, CandidatePage, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery,
};
use tantivy::collector::sort_key::{SortBySimilarityScore, SortByStaticFastValue};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{
    AllQuery, BooleanQuery, ConstScoreQuery, InvertedIndexRangeQuery, Occur, Query, TermQuery,
};
use tantivy::schema::{
    FAST, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{TextAnalyzer, Token, TokenStream, Tokenizer};
use tantivy::{Index, IndexReader, IndexWriter, Order, ReloadPolicy, TantivyDocument, Term, doc};

pub mod analysis;

pub use analysis::ANALYSIS_ID;

/// What this backend says about itself: a side-band that provides keyword
/// search from an index it builds, in a directory the processes of one host
/// can share.
pub const DECLARATION: BackendDeclaration = BackendDeclaration {
    kind: "tantivy",
    roles: &[Role::Sideband],
    guarantees: &[],
    capabilities: &[(Capability::KeywordSearch, Cost::Index)],
    shared_across_processes: true,
    conformance: &[Role::Sideband],
    purges: &[Role::Sideband],
    baseline: false,
};

const WRITER_BUDGET_BYTES: usize = 20_000_000;

/// The field that holds the position of the record a passage was written by.
const WRITTEN_AT: &str = "written_at";
/// The field that holds the index of the effect that wrote a passage.
const EFFECT_INDEX: &str = "effect_index";
/// The field that holds where a passage starts in its body.
const START: &str = "start";

#[derive(Clone)]
pub struct TantivyIndex {
    indexes: Arc<Indexes>,
}

struct Indexes {
    root: PathBuf,
    tenants: Mutex<HashMap<String, TenantHandle>>,
}

struct TenantHandle {
    index: Index,
    reader: IndexReader,
    /// The commit the reader was last loaded at, as the directory named it.
    loaded: String,
}

// The per-tenant handles hold tantivy writers and readers, which have no Debug.
impl std::fmt::Debug for TantivyIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TantivyIndex")
            .field("root", &self.indexes.root)
            .finish_non_exhaustive()
    }
}

impl TantivyIndex {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            indexes: Arc::new(Indexes {
                root: root.into(),
                tenants: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Run index work on the blocking pool: tantivy reads and commits block.
    async fn run<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&Indexes, &TenantId) -> Result<T, IndexError> + Send + 'static,
    ) -> Result<T, IndexError> {
        let indexes = Arc::clone(&self.indexes);
        let tenant = tenant.clone();
        tokio::task::spawn_blocking(move || work(&indexes, &tenant))
            .await
            .unwrap_or_else(|error| {
                Err(IndexError::Io(format!(
                    "the index task did not finish: {error}"
                )))
            })
    }
}

impl Indexes {
    fn with_tenant<T>(
        &self,
        tenant: &TenantId,
        action: impl FnOnce(&mut TenantHandle) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        let key = tenant.to_string();
        let mut tenants = self
            .tenants
            .lock()
            .map_err(|_| IndexError::Corrupt("the tenant map lock is poisoned".to_owned()))?;
        if !tenants.contains_key(&key) {
            let handle = TenantHandle::open(&self.root.join(&key).join("index").join("keyword"))?;
            tenants.insert(key.clone(), handle);
        }
        let handle = tenants
            .get_mut(&key)
            .ok_or_else(|| IndexError::Corrupt("the tenant handle vanished".to_owned()))?;
        action(handle)
    }
}

impl TenantHandle {
    fn open(directory: &PathBuf) -> Result<Self, IndexError> {
        let meta = directory.join("meta.json");
        let index = if meta.exists() {
            let bytes = std::fs::read(&meta).map_err(|error| IndexError::Io(error.to_string()))?;
            let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| IndexError::Corrupt(error.to_string()))?;
            if !parsed
                .get("segments")
                .is_some_and(serde_json::Value::is_array)
            {
                return Err(IndexError::Corrupt(
                    "meta.json is not a tantivy meta".to_owned(),
                ));
            }
            Index::open_in_dir(directory).map_err(|error| IndexError::Corrupt(error.to_string()))?
        } else {
            std::fs::create_dir_all(directory)
                .map_err(|error| IndexError::Io(error.to_string()))?;
            Index::create_in_dir(directory, schema())
                .map_err(|error| IndexError::Io(error.to_string()))?
        };
        index
            .tokenizers()
            .register("engram", TextAnalyzer::from(GramTokenizer));
        // The commit is read before the reader is made: a commit that lands
        // in between is then loaded once more than needed, never missed.
        let loaded = commit_of(&index)?;
        // The reader is loaded by hand, after a commit here and before a
        // search when another process committed, so no watcher thread is
        // started. A watcher outlives a dropped handle and keeps touching
        // the directory, which made removing it during a reset fail now and
        // then ("Directory not empty").
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(|error| IndexError::Io(error.to_string()))?;
        Ok(Self {
            index,
            reader,
            loaded,
        })
    }

    /// A writer for one piece of work. It takes the directory's writer
    /// lock, and [`Self::commit`] gives the lock back.
    fn writer(&self) -> Result<IndexWriter, IndexError> {
        self.index
            .writer_with_num_threads(1, WRITER_BUDGET_BYTES)
            .map_err(io)
    }

    /// Commit what `writer` holds under `mark`, let the writer go, and load
    /// the reader at the new commit.
    fn commit(&mut self, writer: IndexWriter, mark: &IndexMark) -> Result<(), IndexError> {
        self.commit_with(writer, mark, Purge::Settled)
    }

    fn commit_with(
        &mut self,
        mut writer: IndexWriter,
        mark: &IndexMark,
        purge: Purge,
    ) -> Result<(), IndexError> {
        let mut prepared = writer.prepare_commit().map_err(io)?;
        prepared.set_payload(&payload(mark, purge));
        prepared.commit().map_err(io)?;
        // A writer that is dropped abandons the merges its commit started,
        // and the index would grow by a segment with every commit.
        writer.wait_merging_threads().map_err(io)?;
        self.load()
    }

    /// Take the erased items out of the backend's own files: merge every
    /// segment into one, which drops the deleted documents and the terms
    /// only they held, collect the files of the segments it replaces, and
    /// record the mark again with the purge it attained. A merge that fails
    /// leaves the mark's purge where it was, so the copy reports what is
    /// true and the next apply tries again.
    /// Retry the purge a failed merge left due; nothing to do when the
    /// last commit finished it.
    fn retry_purge(&mut self, mark: &IndexMark) -> Result<(), IndexError> {
        if purge_due_of(&self.index)? {
            self.purge(mark)?;
        }
        Ok(())
    }

    fn purge(&mut self, mark: &IndexMark) -> Result<(), IndexError> {
        let segments = self.index.searchable_segment_ids().map_err(io)?;
        if !segments.is_empty() {
            let mut writer = self.writer()?;
            writer.merge(&segments).wait().map_err(io)?;
            writer.wait_merging_threads().map_err(io)?;
        }
        let writer = self.writer()?;
        writer.garbage_collect_files().wait().map_err(io)?;
        drop(writer);
        let purged = IndexMark {
            purged: mark.watermark.clone(),
            ..mark.clone()
        };
        self.commit(self.writer()?, &purged)
    }

    /// Load the reader at the commit the directory holds now.
    fn load(&mut self) -> Result<(), IndexError> {
        let now = commit_of(&self.index)?;
        self.reader.reload().map_err(io)?;
        self.loaded = now;
        Ok(())
    }

    /// Load the reader again when the directory holds another commit than
    /// the one it was loaded at: another process changed the index. A
    /// first failure is tried once more, since the other process may be
    /// clearing away the files of the commit before.
    fn refresh(&mut self) -> Result<(), IndexError> {
        if commit_of(&self.index)? == self.loaded {
            return Ok(());
        }
        self.load().or_else(|_| self.load())
    }
}

/// What names a commit of an index: its meta as the directory holds it,
/// with the segments, the stamp and the mark.
fn commit_of(index: &Index) -> Result<String, IndexError> {
    let metas = index.load_metas().map_err(io)?;
    serde_json::to_string(&metas).map_err(|error| IndexError::Corrupt(error.to_string()))
}

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder.add_text_field("item_id", STRING | STORED);
    builder.add_text_field("path", STRING | STORED);
    builder.add_u64_field("version", STORED | FAST);
    builder.add_u64_field(START, STORED | FAST);
    builder.add_u64_field("end", STORED);
    builder.add_u64_field(WRITTEN_AT, FAST);
    builder.add_u64_field(EFFECT_INDEX, FAST);
    builder.add_text_field("origin", STRING);
    builder.add_text_field("domain", STRING);
    builder.add_text_field(
        "terms",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("engram")
                .set_index_option(IndexRecordOption::WithFreqs),
        ),
    );
    builder.build()
}

struct VecStream {
    tokens: Vec<Token>,
    index: usize,
}

impl TokenStream for VecStream {
    fn advance(&mut self) -> bool {
        self.index += 1;
        self.index <= self.tokens.len()
    }
    fn token(&self) -> &Token {
        &self.tokens[self.index - 1]
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.index - 1]
    }
}

#[derive(Clone)]
struct GramTokenizer;

impl Tokenizer for GramTokenizer {
    type TokenStream<'a> = VecStream;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> VecStream {
        let tokens = analysis::grams(text)
            .into_iter()
            .enumerate()
            .map(|(position, (text, _, _))| Token {
                offset_from: 0,
                offset_to: 0,
                position,
                text,
                position_length: 1,
            })
            .collect();
        VecStream { tokens, index: 0 }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value, and this is what it calls"
)]
fn io(error: tantivy::TantivyError) -> IndexError {
    IndexError::Io(error.to_string())
}

/// Whether an erasure's purge was due at the last commit: set before the
/// merge runs and cleared by the commit that finishes it.
fn purge_due_of(index: &Index) -> Result<bool, IndexError> {
    #[derive(serde::Deserialize)]
    struct Payload {
        #[serde(default)]
        purge_due: bool,
    }
    let metas = index.load_metas().map_err(io)?;
    let Some(payload) = metas.payload else {
        return Ok(false);
    };
    let parsed: Payload = serde_json::from_str(&payload)
        .map_err(|error| IndexError::Corrupt(format!("bad index payload: {error}")))?;
    Ok(parsed.purge_due)
}

fn mark_of(index: &Index) -> Result<Option<IndexMark>, IndexError> {
    #[derive(serde::Deserialize)]
    struct Payload {
        indexed_through: u64,
        fingerprint: String,
        #[serde(default)]
        purged: u64,
    }
    let metas = index.load_metas().map_err(io)?;
    let Some(payload) = metas.payload else {
        return Ok(None);
    };
    let parsed: Payload = serde_json::from_str(&payload)
        .map_err(|error| IndexError::Corrupt(format!("bad index payload: {error}")))?;
    Ok(Some(IndexMark {
        watermark: Position::from(parsed.indexed_through),
        fingerprint: parsed.fingerprint,
        purged: Position::from(parsed.purged),
    }))
}

/// Whether the commit that carries a mark leaves a purge due after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purge {
    Settled,
    Due,
}

fn payload(mark: &IndexMark, purge: Purge) -> String {
    serde_json::json!({
        "indexed_through": mark.watermark.0,
        "fingerprint": mark.fingerprint,
        "purged": mark.purged.0,
        "purge_due": purge == Purge::Due,
    })
    .to_string()
}

#[async_trait]
impl KeywordIndex for TantivyIndex {
    fn analysis(&self) -> String {
        ANALYSIS_ID.to_owned()
    }

    async fn mark(&self, tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        self.run(tenant, Indexes::mark).await
    }

    async fn apply(
        &self,
        tenant: &TenantId,
        ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError> {
        let ops = ops.to_vec();
        let mark = mark.clone();
        self.run(tenant, move |indexes, tenant| {
            indexes.apply(tenant, &ops, &mark)
        })
        .await
    }

    async fn retry_purge(&self, tenant: &TenantId, mark: &IndexMark) -> Result<(), IndexError> {
        let mark = mark.clone();
        self.run(tenant, move |indexes, tenant| {
            indexes.retry_purge(tenant, &mark)
        })
        .await
    }

    async fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        let fingerprint = fingerprint.to_owned();
        self.run(tenant, move |indexes, tenant| {
            indexes.reset(tenant, &fingerprint)
        })
        .await
    }

    async fn search(
        &self,
        tenant: &TenantId,
        query: &KeywordQuery,
    ) -> Result<CandidatePage, IndexError> {
        let query = query.clone();
        self.run(tenant, move |indexes, tenant| {
            indexes.search(tenant, &query)
        })
        .await
    }

    fn spans(&self, query: &str, passage: &str) -> Vec<(u64, u64)> {
        let wanted: Vec<String> = analysis::query_terms(query);
        let mut found: Vec<(u64, u64)> = analysis::grams(passage)
            .into_iter()
            .filter(|(term, _, _)| wanted.iter().any(|want| want == term))
            .map(|(_, start, end)| (offset::wire(start), offset::wire(end) - 1))
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }
}

impl Indexes {
    fn mark(&self, tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        self.with_tenant(tenant, |handle| mark_of(&handle.index))
    }

    fn apply(
        &self,
        tenant: &TenantId,
        ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError> {
        self.with_tenant(tenant, |handle| {
            let erasing = ops.iter().any(|op| matches!(op, IndexOp::EraseItem { .. }));
            let purge = if erasing || purge_due_of(&handle.index)? {
                Purge::Due
            } else {
                Purge::Settled
            };
            let writer = handle.writer()?;
            let schema = handle.index.schema();
            let item = schema.get_field("item_id").map_err(io)?;
            let path = schema.get_field("path").map_err(io)?;
            let version = schema.get_field("version").map_err(io)?;
            let start = schema.get_field(START).map_err(io)?;
            let end = schema.get_field("end").map_err(io)?;
            let written_at = schema.get_field(WRITTEN_AT).map_err(io)?;
            let effect_index = schema.get_field(EFFECT_INDEX).map_err(io)?;
            let terms = schema.get_field("terms").map_err(io)?;
            let origin = schema.get_field("origin").map_err(io)?;
            let domain = schema.get_field("domain").map_err(io)?;
            for op in ops {
                let (item_id, passages) = match op {
                    IndexOp::ReplaceItem { item_id, passages } => (item_id, passages.as_slice()),
                    IndexOp::EraseItem { item_id } => (item_id, &[][..]),
                };
                writer.delete_term(Term::from_field_text(item, item_id));
                for passage in passages {
                    writer
                        .add_document(doc!(
                            item => item_id.to_string(),
                            domain => passage.domain.clone(),
                            path => passage.path.to_string(),
                            version => passage.version.0.get(),
                            start => passage.start,
                            end => passage.end,
                            terms => passage.text.clone(),
                            origin => origin_term(passage.origin),
                            written_at => passage.written_at.0,
                            effect_index => passage.effect_index,
                        ))
                        .map_err(io)?;
                }
            }
            // The commit that lands the deletions claims no purge yet: the
            // claim is made after the segments have been merged below.
            let held = mark_of(&handle.index)?.map_or(Position::from(0u64), |last| last.purged);
            let carried = IndexMark {
                purged: held,
                ..mark.clone()
            };
            handle.commit_with(writer, &carried, purge)?;
            if purge == Purge::Due {
                handle.purge(mark)?;
            }
            Ok(())
        })
    }

    fn retry_purge(&self, tenant: &TenantId, mark: &IndexMark) -> Result<(), IndexError> {
        self.with_tenant(tenant, |handle| handle.retry_purge(mark))
    }

    /// Leave an empty index under this fingerprint and the current field
    /// table. An index already built under the current table is emptied in
    /// place; one built under another table (an older program's) is made
    /// again from nothing.
    fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        let key = tenant.to_string();
        let directory = self.root.join(&key).join("index").join("keyword");
        let mut tenants = self
            .tenants
            .lock()
            .map_err(|_| IndexError::Corrupt("the tenant map lock is poisoned".to_owned()))?;
        let handle = match tenants.remove(&key) {
            Some(handle) => handle,
            None => TenantHandle::open(&directory)?,
        };
        let mut handle = if handle.index.schema() == schema() {
            handle
        } else {
            // The reader started no watcher, so once the handle is dropped
            // nothing writes into the directory any more.
            drop(handle);
            // The handle was opened from this directory, so it is there.
            std::fs::remove_dir_all(&directory)
                .map_err(|error| IndexError::Io(error.to_string()))?;
            TenantHandle::open(&directory)?
        };
        let writer = handle.writer()?;
        writer.delete_all_documents().map_err(io)?;
        let mark = IndexMark {
            watermark: Position::from(0u64),
            fingerprint: fingerprint.to_owned(),
            purged: Position::from(0u64),
        };
        handle.commit(writer, &mark)?;
        tenants.insert(key, handle);
        Ok(())
    }

    fn search(&self, tenant: &TenantId, query: &KeywordQuery) -> Result<CandidatePage, IndexError> {
        let wanted = analysis::query_terms(&query.text);
        if wanted.is_empty() {
            return Err(IndexError::NoTerms);
        }
        self.with_tenant(tenant, |handle| {
            handle.refresh()?;
            let searcher = handle.reader.searcher();
            let schema = handle.index.schema();
            let path = schema.get_field("path").map_err(io)?;
            let mut clauses = terms_and_domain(&schema, &wanted, query)?;
            if let Some(prefix) = &query.prefix {
                clauses.push((Occur::Must, under(prefix, path)));
            }
            // Where the reader sees is part of the same query, so the count
            // is of what it sees.
            let Some(filters) = seen_by(&query.seen, path) else {
                return Ok(CandidatePage {
                    candidates: Vec::new(),
                    total: 0,
                });
            };
            clauses.extend(filters);
            // The origin is a clause of the same query, so the count is of
            // the filtered matches.
            if let Some(wanted) = query.origin {
                let origin = schema.get_field("origin").map_err(io)?;
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(origin, origin_term(wanted)),
                        IndexRecordOption::Basic,
                    )),
                ));
            }
            let boolean = BooleanQuery::new(clauses);
            // A limit or offset this target cannot address saturates: the page is
            // then as large as memory allows, or starts past every match.
            // Best score first, and what was written first ahead of what
            // was written later at the same score. The three fast fields
            // decide every tie, so the page does not depend on which
            // segment a passage happens to sit in. Ranking by score alone
            // is left to the backend to break ties by its own layout, which
            // changes with a merge and with a rebuild.
            //
            // The keys are nested in pairs on purpose: a flat tuple of four
            // takes its comparators from `Default` and so orders every part
            // the same way, whatever `Order` each was given.
            let top = TopDocs::with_limit(offset::bound(query.limit.max(1)))
                .and_offset(offset::bound(query.offset))
                .order_by((
                    SortBySimilarityScore,
                    (
                        (
                            SortByStaticFastValue::<u64>::for_field(WRITTEN_AT),
                            Order::Asc,
                        ),
                        (
                            (
                                SortByStaticFastValue::<u64>::for_field(EFFECT_INDEX),
                                Order::Asc,
                            ),
                            (SortByStaticFastValue::<u64>::for_field(START), Order::Asc),
                        ),
                    ),
                ));
            let (total, docs) = searcher.search(&boolean, &(Count, top)).map_err(io)?;
            let mut candidates = Vec::with_capacity(docs.len());
            for (ranked, address) in docs {
                let (score, _) = ranked;
                let document: TantivyDocument = searcher.doc(address).map_err(io)?;
                let item_id = document
                    .get_first(schema.get_field("item_id").map_err(io)?)
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| IndexError::Corrupt("a hit carries no item id".to_owned()))?;
                let path_value = document
                    .get_first(schema.get_field("path").map_err(io)?)
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| IndexError::Corrupt("a hit carries no path".to_owned()))?;
                let version = document
                    .get_first(schema.get_field("version").map_err(io)?)
                    .and_then(|value| value.as_u64())
                    .ok_or_else(|| IndexError::Corrupt("a hit carries no version".to_owned()))?;
                let start = document
                    .get_first(schema.get_field("start").map_err(io)?)
                    .and_then(|value| value.as_u64())
                    .ok_or_else(|| IndexError::Corrupt("a hit carries no start".to_owned()))?;
                let end = document
                    .get_first(schema.get_field("end").map_err(io)?)
                    .and_then(|value| value.as_u64())
                    .ok_or_else(|| IndexError::Corrupt("a hit carries no end".to_owned()))?;
                candidates.push(Candidate {
                    item_id: ItemId::try_from(item_id.to_owned())
                        .map_err(|error| IndexError::Corrupt(error.to_string()))?,
                    version: Version::from(
                        std::num::NonZeroU64::new(version)
                            .ok_or_else(|| IndexError::Corrupt("a zero version".to_owned()))?,
                    ),
                    start,
                    end,
                    score,
                });
                let _ = path_value;
            }
            Ok(CandidatePage {
                candidates,
                total: offset::wire(total),
            })
        })
    }
}

/// How an origin is spelled in the index.
fn origin_term(origin: Origin) -> &'static str {
    match origin {
        Origin::Original => "original",
        Origin::Derived => "derived",
    }
}

/// One clause of a boolean query.
type Clause = (Occur, Box<dyn Query>);

/// The first clauses of a search: its terms, and the domain it is in.
///
/// The terms are one required clause of their own: beside a filter clause
/// of the outer query, should-clauses would be optional, and a passage with
/// none of the terms would match and be counted. The domain clause, like
/// the reader's areas, filters and adds nothing to a passage's score.
fn terms_and_domain(
    schema: &Schema,
    wanted: &[String],
    query: &KeywordQuery,
) -> Result<Vec<Clause>, IndexError> {
    let terms = schema.get_field("terms").map_err(io)?;
    let domain = schema.get_field("domain").map_err(io)?;
    let occurrence = if query.all_terms {
        Occur::Must
    } else {
        Occur::Should
    };
    let each: Vec<Clause> = wanted
        .iter()
        .map(|term| {
            let term = Term::from_field_text(terms, term);
            let query: Box<dyn Query> =
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs));
            (occurrence, query)
        })
        .collect();
    let in_domain = TermQuery::new(
        Term::from_field_text(domain, &query.domain),
        IndexRecordOption::Basic,
    );
    Ok(vec![
        (Occur::Must, Box::new(BooleanQuery::new(each))),
        (
            Occur::Must,
            Box::new(ConstScoreQuery::new(Box::new(in_domain), 0.0)),
        ),
    ])
}

/// The clauses that keep a search to where its reader sees: for each party,
/// a path in one of its areas, each a prefix less the prefixes cut out of
/// it. They filter and add nothing to a passage's score. `None` when a party
/// sees nothing at all.
fn seen_by(seen: &Seen, path: tantivy::schema::Field) -> Option<Vec<Clause>> {
    let Seen::Parties(parties) = seen else {
        return Some(Vec::new());
    };
    let mut clauses: Vec<Clause> = Vec::with_capacity(parties.len());
    for party in parties {
        if party.is_empty() {
            return None;
        }
        let mut areas: Vec<Clause> = Vec::with_capacity(party.len());
        for area in party {
            let mut parts = vec![(Occur::Must, under(&area.prefix, path))];
            for cut in &area.except {
                parts.push((Occur::MustNot, under(cut, path)));
            }
            areas.push((Occur::Should, Box::new(BooleanQuery::new(parts))));
        }
        let filter = ConstScoreQuery::new(Box::new(BooleanQuery::new(areas)), 0.0);
        clauses.push((Occur::Must, Box::new(filter)));
    }
    Some(clauses)
}

/// The paths that start with `prefix`: the path terms from `prefix` up to
/// the least byte string after all of them. A range over the term
/// dictionary, with no pattern to compile. The upper bound is a bytes term:
/// one past the prefix need not be UTF-8, and the range reads only the value
/// bytes of its bounds.
fn under(prefix: &str, path: tantivy::schema::Field) -> Box<dyn Query> {
    if prefix.is_empty() {
        return Box::new(AllQuery);
    }
    let upper = past(prefix.as_bytes()).map_or(Bound::Unbounded, |bytes| {
        Bound::Excluded(Term::from_field_bytes(path, &bytes))
    });
    Box::new(InvertedIndexRangeQuery::new(
        Bound::Included(Term::from_field_text(path, prefix)),
        upper,
    ))
}

/// The least byte string greater than every string that starts with
/// `prefix`, if there is one.
fn past(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = prefix.to_vec();
    while let Some(last) = bytes.pop() {
        if last < u8::MAX {
            bytes.push(last + 1);
            return Some(bytes);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use engram_contract::Path as ContractPath;
    use engram_data::PassageDoc;

    fn wait<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds")
            .block_on(future)
    }

    fn found_under(root: &std::path::Path, needle: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(root) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if found_under(&path, needle) {
                    return true;
                }
            } else if let Ok(bytes) = std::fs::read(&path)
                && bytes.windows(needle.len()).any(|window| window == needle)
            {
                return true;
            }
        }
        false
    }

    /// A merge that failed after the deletion commit leaves the purge due;
    /// the next retry merges the segments and clears the files.
    #[test]
    fn a_purge_left_due_is_retried_and_clears_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keyword");
        let index = TantivyIndex::new(&root);
        let a = TenantId::try_from("tenant-a").unwrap();
        let needle = "retry-purge-needle-5c1e";
        let path = format!("notes/{needle}.md");
        let gone = ItemId::try_from("gone").unwrap();
        let passage = PassageDoc {
            domain: "default".to_owned(),
            path: ContractPath::try_from(path.as_str()).unwrap(),
            version: engram_contract::Version::from(std::num::NonZeroU64::new(1).unwrap()),
            start: 0,
            end: u64::try_from(needle.len()).unwrap() - 1,
            text: needle.to_owned(),
            origin: engram_contract::Origin::Original,
            written_at: Position::from(1u64),
            effect_index: 0,
        };
        let first = IndexMark {
            watermark: Position::from(1u64),
            fingerprint: "test".to_owned(),
            purged: Position::from(0u64),
        };
        wait(index.apply(
            &a,
            &[IndexOp::ReplaceItem {
                item_id: gone,
                passages: vec![passage],
            }],
            &first,
        ))
        .unwrap();
        assert!(found_under(&root, needle.as_bytes()));
        let due = IndexMark {
            watermark: Position::from(2u64),
            fingerprint: "test".to_owned(),
            purged: Position::from(0u64),
        };
        index
            .indexes
            .with_tenant(&a, |handle| {
                let writer = handle.writer()?;
                let schema = handle.index.schema();
                let item = schema.get_field("item_id").map_err(io)?;
                writer.delete_term(Term::from_field_text(item, "gone"));
                handle.commit_with(writer, &due, Purge::Due)
            })
            .unwrap();
        let behind = wait(index.mark(&a)).unwrap().unwrap();
        assert_eq!((behind.watermark.0, behind.purged.0), (2, 0));
        wait(index.retry_purge(&a, &behind)).unwrap();
        let cleared = wait(index.mark(&a)).unwrap().unwrap();
        assert_eq!((cleared.watermark.0, cleared.purged.0), (2, 2));
        assert!(!found_under(&root, needle.as_bytes()));
        let still_due = index
            .indexes
            .with_tenant(&a, |handle| purge_due_of(&handle.index))
            .unwrap();
        assert!(!still_due);
    }
}
