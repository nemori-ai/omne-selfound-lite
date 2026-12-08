//! The tantivy keyword side-band.
//!
//! One index directory per tenant at `<root>/<tenant>/index/keyword`. The
//! watermark and analysis identifier live in the commit payload, so content
//! and mark are written atomically. The body is never stored: a hit is a
//! passage address, and the read face fetches the text from current state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use engram_contract::{ItemId, Origin, Position, TenantId, Version};
use engram_data::offset;
use engram_data::{
    Candidate, CandidatePage, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery,
};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, Occur, Query, RegexQuery, TermQuery};
use tantivy::schema::{
    FAST, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{TextAnalyzer, Token, TokenStream, Tokenizer};
use tantivy::{Index, IndexReader, IndexWriter, TantivyDocument, Term, doc};

pub mod analysis;

pub use analysis::ANALYSIS_ID;

const WRITER_BUDGET_BYTES: usize = 20_000_000;

pub struct TantivyIndex {
    root: PathBuf,
    tenants: Mutex<HashMap<String, TenantHandle>>,
}

struct TenantHandle {
    index: Index,
    writer: Mutex<IndexWriter>,
    reader: IndexReader,
}

// The per-tenant handles hold tantivy writers and readers, which have no Debug.
impl std::fmt::Debug for TantivyIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TantivyIndex")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl TantivyIndex {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            tenants: Mutex::new(HashMap::new()),
        }
    }

    fn with_tenant<T>(
        &self,
        tenant: &TenantId,
        action: impl FnOnce(&TenantHandle) -> Result<T, IndexError>,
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
            .get(&key)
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
        let writer = index
            .writer_with_num_threads(1, WRITER_BUDGET_BYTES)
            .map_err(|error| IndexError::Io(error.to_string()))?;
        let reader = index
            .reader()
            .map_err(|error| IndexError::Io(error.to_string()))?;
        Ok(Self {
            index,
            writer: Mutex::new(writer),
            reader,
        })
    }
}

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder.add_text_field("item_id", STRING | STORED);
    builder.add_text_field("path", STRING | STORED);
    builder.add_u64_field("version", STORED | FAST);
    builder.add_u64_field("start", STORED);
    builder.add_u64_field("end", STORED);
    builder.add_text_field("origin", STRING);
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

fn mark_of(index: &Index) -> Result<Option<IndexMark>, IndexError> {
    #[derive(serde::Deserialize)]
    struct Payload {
        indexed_through: u64,
        fingerprint: String,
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
    }))
}

fn payload(mark: &IndexMark) -> String {
    serde_json::json!({
        "indexed_through": mark.watermark.0,
        "fingerprint": mark.fingerprint,
    })
    .to_string()
}

impl KeywordIndex for TantivyIndex {
    fn analysis(&self) -> String {
        ANALYSIS_ID.to_owned()
    }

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
            let mut writer = handle
                .writer
                .lock()
                .map_err(|_| IndexError::Corrupt("the writer lock is poisoned".to_owned()))?;
            let schema = handle.index.schema();
            let item = schema.get_field("item_id").map_err(io)?;
            let path = schema.get_field("path").map_err(io)?;
            let version = schema.get_field("version").map_err(io)?;
            let start = schema.get_field("start").map_err(io)?;
            let end = schema.get_field("end").map_err(io)?;
            let terms = schema.get_field("terms").map_err(io)?;
            let origin = schema.get_field("origin").map_err(io)?;
            for op in ops {
                let IndexOp::ReplaceItem { item_id, passages } = op;
                writer.delete_term(Term::from_field_text(item, item_id));
                for passage in passages {
                    writer
                        .add_document(doc!(
                            item => item_id.to_string(),
                            path => passage.path.to_string(),
                            version => passage.version.0.get(),
                            start => passage.start,
                            end => passage.end,
                            terms => passage.text.clone(),
                            origin => origin_term(passage.origin),
                        ))
                        .map_err(io)?;
                }
            }
            let mut prepared = writer.prepare_commit().map_err(io)?;
            prepared.set_payload(&payload(mark));
            prepared.commit().map_err(io)?;
            handle.reader.reload().map_err(io)?;
            Ok(())
        })
    }

    /// The directory is made again from nothing, so the empty index has this
    /// backend's current field table, whatever table the old one was built
    /// under.
    fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        let key = tenant.to_string();
        let directory = self.root.join(&key).join("index").join("keyword");
        let mut tenants = self
            .tenants
            .lock()
            .map_err(|_| IndexError::Corrupt("the tenant map lock is poisoned".to_owned()))?;
        // The open handle holds the directory's writer lock; it goes first.
        tenants.remove(&key);
        match std::fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(IndexError::Io(error.to_string())),
        }
        let handle = TenantHandle::open(&directory)?;
        {
            let mut writer = handle
                .writer
                .lock()
                .map_err(|_| IndexError::Corrupt("the writer lock is poisoned".to_owned()))?;
            let mark = IndexMark {
                watermark: Position::from(0u64),
                fingerprint: fingerprint.to_owned(),
            };
            let mut prepared = writer.prepare_commit().map_err(io)?;
            prepared.set_payload(&payload(&mark));
            prepared.commit().map_err(io)?;
        }
        handle.reader.reload().map_err(io)?;
        tenants.insert(key, handle);
        Ok(())
    }

    fn search(&self, tenant: &TenantId, query: &KeywordQuery) -> Result<CandidatePage, IndexError> {
        let wanted = analysis::query_terms(&query.text);
        if wanted.is_empty() {
            return Err(IndexError::NoTerms);
        }
        self.with_tenant(tenant, |handle| {
            let searcher = handle.reader.searcher();
            let schema = handle.index.schema();
            let terms = schema.get_field("terms").map_err(io)?;
            let path = schema.get_field("path").map_err(io)?;
            let occurrence = if query.all_terms {
                Occur::Must
            } else {
                Occur::Should
            };
            let mut clauses: Vec<(Occur, Box<dyn Query>)> = wanted
                .iter()
                .map(|term| {
                    let term = Term::from_field_text(terms, term);
                    let query: Box<dyn Query> =
                        Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs));
                    (occurrence, query)
                })
                .collect();
            if let Some(prefix) = &query.prefix {
                let pattern = format!("{}.*", regex_escape(prefix));
                clauses.push((
                    Occur::Must,
                    Box::new(
                        RegexQuery::from_pattern(&pattern, path)
                            .map_err(|error| IndexError::Io(error.to_string()))?,
                    ),
                ));
            }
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
            let top = TopDocs::with_limit(offset::bound(query.limit.max(1)))
                .and_offset(offset::bound(query.offset))
                .order_by_score();
            let (total, docs) = searcher.search(&boolean, &(Count, top)).map_err(io)?;
            let mut candidates = Vec::with_capacity(docs.len());
            for (score, address) in docs {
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

/// How an origin is spelled in the index.
fn origin_term(origin: Origin) -> &'static str {
    match origin {
        Origin::Original => "original",
        Origin::Derived => "derived",
    }
}

fn regex_escape(literal: &str) -> String {
    let mut escaped = String::with_capacity(literal.len());
    for character in literal.chars() {
        if "\\^$.|?*+()[]{}".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}
