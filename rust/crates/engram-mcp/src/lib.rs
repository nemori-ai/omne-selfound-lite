//! The MCP face.
//!
//! The tool definitions come from the contract; each call is authenticated
//! from the request's own headers, authorized against the tool's verb, and
//! then dispatched to the tenant's services. The tool result carries the
//! contract's own result JSON: no shape is invented here.

use std::collections::BTreeMap;
use std::sync::Arc;

use engram_access::Kind;
use engram_boundary::{BoundaryError, Principal, Tokens, Verb};
use engram_contract::{
    CallerInfo, CallerInfoKind, CallerVerb, DerivedFrom, DescribeRequest, EditReceipt, ErrorCode,
    Field, GraphReceipt, GraphWalkRequest, GraphWriteRequest, GraphWriteResult, ItemDeleteRequest,
    ItemEraseRequest, ItemHistoryRequest, ItemId, ItemLineageRequest, ItemListRequest,
    ItemMoveRequest, MediaPutRequest, MediaRangeRequest, MediaStatRequest, NodeListRequest,
    NodeReadRequest, NodeRef, Place, PlacedPoint, PlacedRange, SearchRequest, SearchRequestMatch,
    SearchRequestMode, ServiceInfo, ServiceLimits, TOOL_SCHEMAS, TextAppendRequest,
    TextEditRequest, TextEditResult, TextPutRequest, TextReadRequest, ToolSummary,
    TypeDefineRequest, TypeDefineResult, TypeListRequest, TypeReceipt, Written,
};
use engram_contract::{ChangesRequest, ChangesResult, ItemLocateRequest, ReadSummary};
use engram_data::bucket::Rejection;
use engram_data::changes::{Asked, CHANGES_LIMIT, CHANGES_WAIT_MS, changes};
use engram_data::composition::Plan;
use engram_data::describe::{Wiring, describe};
use engram_data::graph::{list_nodes, list_types, read_node, type_as_it_stands};
use engram_data::keyring::Keyring;
use engram_data::lineage::item_lineage;
use engram_data::place::{LOCATE_VERSIONS, item_locate};
use engram_data::ports::UploadLimits;
use engram_data::record::{RecordedSettled, RecordedType};
use engram_data::scope::ReadScope;
use engram_data::walk::{Walk, walk};
use engram_data::{
    Address, Answer, KeywordRequest, Landed, LiteralQuery, LogStore, Projector, ReadError, Source,
    StateStore, StateView, Writer, list_items, list_versions, read_media_range, read_text_range,
    search_keyword, search_literal, stat_media,
};
use engram_kernel::{Attribution, Batch, Envelope, Ref, Target};
use http::request::Parts;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::{RoleServer, ServerHandler};
use serde_json::{Value, json};
use tokio::time::{Duration, Instant, sleep, timeout};

mod access;
mod domains;
mod model;

/// One tenant's services. A writer is tenant-scoped by construction.
pub struct TenantRuntime {
    pub writer: Writer,
    /// The tenant's current state. Every read opens one view of it.
    pub states: Arc<dyn StateStore>,
    /// The tenant's log, for reading the values of past versions.
    pub log: Arc<dyn LogStore>,
    /// The keys the log's records are opened with.
    pub keyring: Arc<Keyring>,
    pub projector: Option<Arc<Projector>>,
}

// The state and the log are trait objects with no Debug of their own.
impl std::fmt::Debug for TenantRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantRuntime")
            .field("writer", &self.writer)
            .field("projector", &self.projector)
            .finish_non_exhaustive()
    }
}

/// The tenants this daemon serves, keyed by tenant id.
#[derive(Debug)]
pub struct Runtime {
    tenants: BTreeMap<String, Arc<TenantRuntime>>,
    /// The composition this process was assembled from. What `describe`
    /// says is served, and by which backend, is read from it.
    pub plan: Plan,
    /// The content endpoint; `None` when the composition has no content
    /// role and no endpoint is served.
    pub content: Option<ContentFace>,
    /// The largest byte range one `media_read` may resolve.
    pub range_limit: u64,
    /// The most writes a writer commits together.
    pub group_limit: usize,
    /// How long a master key is used before a rotation is due.
    pub rotation_days: u64,
}

/// The content endpoint as this process serves it.
#[derive(Clone, Debug)]
pub struct ContentFace {
    /// The base URL the endpoint is reachable at.
    pub base: String,
    /// The largest body one whole `PUT` may carry.
    pub put_limit: u64,
    /// The bounds on uploads in parts.
    pub uploads: UploadLimits,
}

impl Runtime {
    pub fn new(tenants: BTreeMap<String, Arc<TenantRuntime>>, plan: Plan) -> Self {
        Self {
            tenants,
            plan,
            content: None,
            range_limit: 0,
            group_limit: 1,
            rotation_days: engram_data::describe::ROTATION_PERIOD_DAYS,
        }
    }

    pub fn tenant(&self, tenant: &engram_contract::TenantId) -> Option<Arc<TenantRuntime>> {
        let key = tenant.to_string();
        self.tenants.get(&key).cloned()
    }
}

/// What every session is told when it connects: what the store is, how it
/// is addressed and what each tool is for. A constant, so it carries nothing
/// that was stored and is the same for every tenant.
pub const INSTRUCTIONS: &str = include_str!("../../../../contracts/engram/v1/instructions.md");

/// The agent tools the contract declares, in its order.
const EXPOSED_TOOLS: [&str; 28] = [
    "text_write",
    "text_append",
    "text_read",
    "item_list",
    "media_write",
    "media_stat",
    "media_read",
    "search",
    "item_move",
    "item_delete",
    "item_erase",
    "item_history",
    "item_lineage",
    "type_define",
    "type_list",
    "graph_write",
    "node_read",
    "node_list",
    "graph_walk",
    "text_edit",
    "changes",
    "item_locate",
    "describe",
    "access_grant",
    "access_list",
    "domain_create",
    "model_read",
    "model_change",
];

#[derive(Debug)]
pub struct EngramMcp {
    runtime: Arc<Runtime>,
    tokens: Tokens,
}

/// Where the caller reads in the read's domain: the path
/// prefixes its grants reach and the declared types it reads.
async fn reads_in(source: &Source<'_>) -> Result<ReadSummary, ReadError> {
    let schema = engram_data::state::schema(source.view, source.scope.domain()).await?;
    Ok(ReadSummary {
        domain: source.scope.domain().to_owned(),
        prefixes: source.scope.scan(""),
        types: schema
            .types
            .iter()
            .filter(|decl| source.scope.sees_type(&decl.name))
            .map(|decl| decl.name.clone())
            .collect(),
    })
}

/// The domain a call works in: the one its arguments name, or the default
/// one. A name of the wrong shape is refused; a domain the tenant does not
/// have, or that the caller reads nothing in, is answered the same way.
async fn domain_of(
    runtime: &TenantRuntime,
    principal: &Principal,
    arguments: &Value,
) -> Result<String, BoundaryError> {
    let name = match arguments.get("domain") {
        None | Some(Value::Null) => return Ok(engram_data::keys::DEFAULT_DOMAIN.to_owned()),
        Some(Value::String(name)) => name.clone(),
        Some(_) => {
            return Err(BoundaryError::InvalidRequest(
                "domain is a domain's name".to_owned(),
            ));
        }
    };
    if !engram_data::domain::well_formed(&name) {
        return Err(BoundaryError::InvalidRequest(format!(
            "`{name}` is not a domain name: lowercase letters, digits and hyphens, starting with \
             a letter or a digit"
        )));
    }
    if name == engram_data::keys::DEFAULT_DOMAIN {
        return Ok(name);
    }
    let view = open_view(runtime, &principal.tenant).await?;
    let view = view.as_ref();
    let exists = engram_data::domain::exists(view, &name)
        .await
        .map_err(|error| {
            BoundaryError::Named(
                ErrorCode::Maintenance,
                format!("the tenant's domains cannot be read: {error:?}"),
            )
        })?;
    if exists && read_scope(view, principal, &name).await?.reads_in_domain() {
        Ok(name)
    } else {
        Err(access::domain_not_found(&name))
    }
}

/// What one read by `principal` in `domain` may see in `view`.
async fn read_scope(
    view: &dyn StateView,
    principal: &Principal,
    domain: &str,
) -> Result<ReadScope, BoundaryError> {
    ReadScope::of(view, &access::caller(principal), domain)
        .await
        .map_err(|error| {
            BoundaryError::Named(
                ErrorCode::Maintenance,
                format!("the grants cannot be read: {error:?}"),
            )
        })
}

/// One view of the tenant's current state, for one read.
async fn open_view(
    runtime: &TenantRuntime,
    tenant: &engram_contract::TenantId,
) -> Result<Box<dyn StateView>, BoundaryError> {
    runtime.states.view(tenant).await.map_err(|error| {
        BoundaryError::Named(
            ErrorCode::Maintenance,
            format!("the current state cannot be read: {error:?}"),
        )
    })
}

async fn listing(
    source: &Source<'_>,
    request: &ItemListRequest,
) -> Result<engram_contract::ItemListResult, ReadError> {
    let prefix = request
        .prefix
        .as_ref()
        .map_or_default(|prefix| String::from(prefix.clone()));
    list_items(
        source.view,
        source.scope,
        &prefix,
        request.kind.map(kind_filter),
        request.cursor.as_ref(),
        request.limit.map(std::num::NonZero::get),
        request.at_least.as_ref(),
    )
    .await
}

impl EngramMcp {
    pub fn new(runtime: Arc<Runtime>, tokens: Tokens) -> Self {
        Self { runtime, tokens }
    }

    fn principal(
        &self,
        context: &rmcp::service::RequestContext<RoleServer>,
    ) -> Result<Principal, BoundaryError> {
        let parts = context
            .extensions
            .get::<Parts>()
            .ok_or(BoundaryError::NoGrant)?;
        self.tokens.authenticate(&parts.headers)
    }

    fn tool_schemas() -> Vec<Tool> {
        let document: Value = serde_json::from_str(TOOL_SCHEMAS).expect("the contract parses");
        let tools = document["tools"].as_array().expect("tools is an array");
        tools
            .iter()
            .filter(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| EXPOSED_TOOLS.contains(&name))
            })
            .map(|tool| {
                let schema = tool["input_schema"]
                    .as_object()
                    .expect("an input schema is an object")
                    .clone();
                Tool::new(
                    tool["name"].as_str().expect("a tool has a name").to_owned(),
                    tool["description"]
                        .as_str()
                        .expect("a tool has a description")
                        .to_owned(),
                    Arc::new(schema),
                )
            })
            .collect()
    }

    /// Hand a call to its tool. Whether a write is the caller's to make is
    /// judged by the writer, against the grants as they stand at the
    /// write's place in the commit order; a read is checked before it is
    /// served.
    async fn dispatch(
        &self,
        principal: &Principal,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, BoundaryError> {
        if !EXPOSED_TOOLS.contains(&tool) {
            return Err(unknown_tool(tool));
        }
        let tenant = principal.tenant.clone();
        let runtime = self.runtime.tenant(&tenant).ok_or(BoundaryError::NoGrant)?;
        // A tenant under maintenance is not served: every tool answers
        // `maintenance` with the reason, and nothing is read or written.
        if let Some(reason) = runtime.log.maintenance(&tenant).await.map_err(|error| {
            BoundaryError::Named(
                ErrorCode::Maintenance,
                format!("the maintenance mark cannot be read: {error:?}"),
            )
        })? {
            return Err(BoundaryError::Named(ErrorCode::Maintenance, reason));
        }
        match tool {
            "access_grant" => {
                return access::grant(&runtime, &self.tokens, principal, arguments).await;
            }
            "access_list" => return access::list(&runtime, principal, arguments).await,
            "domain_create" => return domains::create(&runtime, principal, arguments).await,
            _ => {}
        }
        let domain = domain_of(&runtime, principal, &arguments).await?;
        let domain = domain.as_str();
        match tool {
            "type_define" => declare_type(&runtime, principal, domain, arguments).await,
            "model_change" => {
                model::change(&runtime, &self.runtime.plan, principal, domain, arguments).await
            }
            "graph_write" => write_graph(&runtime, principal, domain, arguments).await,
            "text_edit" => edit_text(&runtime, principal, domain, arguments).await,
            "changes" => feed(&runtime, principal, domain, arguments).await,
            "text_write" | "text_append" | "media_write" | "item_move" | "item_delete"
            | "item_erase" => {
                let write = write_of(tool, arguments)?;
                commit_one(&runtime, principal, domain, tool, write).await
            }
            _ => {
                self.read(&runtime, principal, domain, tool, arguments)
                    .await
            }
        }
    }

    /// Answer one read tool from the tenant's committed state.
    async fn read(
        &self,
        runtime: &TenantRuntime,
        principal: &Principal,
        domain: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, BoundaryError> {
        let tenant = &principal.tenant;
        // One view for the whole read: everything it takes from current
        // state is the state at this view's watermark.
        let view = open_view(runtime, tenant).await?;
        let view = view.as_ref();
        // What the read may see, from the grants in force in this view.
        let scope = read_scope(view, principal, domain).await?;
        let source = Source {
            tenant,
            view,
            log: runtime.log.as_ref(),
            keyring: runtime.keyring.as_ref(),
            scope: &scope,
        };
        match tool {
            "text_read" => {
                let request: TextReadRequest = parse(arguments)?;
                answered(
                    read_text_range(
                        &source,
                        &address(request.path, request.item_id, request.version)?,
                        request.start,
                        request.end,
                        request.at_least.as_ref(),
                    )
                    .await,
                )
            }
            "search" => search(runtime, &source, &parse(arguments)?).await,
            "media_stat" => {
                let request: MediaStatRequest = parse(arguments)?;
                answered(
                    stat_media(
                        &source,
                        &address(request.path, request.item_id, request.version)?,
                        request.at_least.as_ref(),
                    )
                    .await,
                )
            }
            "media_read" => {
                let request: MediaRangeRequest = parse(arguments)?;
                let content_base = self.content_base()?;
                answered(
                    read_media_range(
                        &source,
                        &address(request.path, request.item_id, request.version)?,
                        request.start,
                        request.end,
                        request.at_least.as_ref(),
                        content_base,
                        self.runtime.range_limit,
                    )
                    .await,
                )
            }
            "item_list" => answered(listing(&source, &parse(arguments)?).await),
            "item_history" => {
                let request: ItemHistoryRequest = parse(arguments)?;
                answered(
                    list_versions(
                        view,
                        &scope,
                        &address(request.path, request.item_id, None)?,
                        request.cursor.as_ref(),
                        request.limit.map(std::num::NonZero::get),
                        request.at_least.as_ref(),
                    )
                    .await,
                )
            }
            "type_list" | "node_read" | "node_list" | "graph_walk" | "model_read" => {
                read_structure(&source, tool, arguments).await
            }
            "item_locate" => locate_range(&source, parse(arguments)?).await,
            "item_lineage" => {
                let request: ItemLineageRequest = parse(arguments)?;
                answered(
                    item_lineage(
                        &source,
                        &address(request.path, request.item_id, request.version)?,
                        request.direction,
                        request.cursor.as_deref(),
                        request.limit.map(std::num::NonZero::get),
                        request.at_least.as_ref(),
                    )
                    .await,
                )
            }
            "describe" => {
                let request: DescribeRequest = parse(arguments)?;
                answered(
                    self.describe(runtime, principal, &source, request.at_least.as_ref())
                        .await,
                )
            }
            other => Err(unknown_tool(other)),
        }
    }

    /// Where media bytes are served from, when this deployment serves any.
    fn content_base(&self) -> Result<&String, BoundaryError> {
        self.runtime
            .content
            .as_ref()
            .map(|face| &face.base)
            .ok_or_else(|| {
                BoundaryError::Named(
                    ErrorCode::Unsupported,
                    "this deployment has no content role, so it serves no media bytes".to_owned(),
                )
            })
    }

    /// Where the key hierarchy stands, as the description reports it: the
    /// current master, when it was made, the period in force, and how many
    /// erasures the held masters still keep from being permanent.
    async fn key_status(
        &self,
        runtime: &TenantRuntime,
        tenant: &engram_contract::TenantId,
        source: &Source<'_>,
    ) -> Result<engram_contract::KeyStatus, ReadError> {
        let last_erasure = engram_data::describe::last_erasure(source).await?;
        runtime.keyring.refresh();
        let rotated_unix = runtime.keyring.rotated_unix();
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let rotation_due = rotated_unix
            .is_some_and(|at| now_unix.saturating_sub(at) > self.runtime.rotation_days * 86_400);
        let not_permanent_erasures = runtime
            .keyring
            .not_permanent(tenant, last_erasure.as_ref())
            .await
            .map_err(|error| ReadError {
                code: ErrorCode::Maintenance,
                message: format!("the key role cannot be read: {error:?}"),
            })?;
        Ok(engram_contract::KeyStatus {
            master: runtime.keyring.current_master().to_string(),
            rotated_unix,
            period_days: std::num::NonZeroU64::new(self.runtime.rotation_days.max(1))
                .expect("one day is not zero"),
            rotation_due,
            not_permanent_erasures,
        })
    }

    /// The self-description, from what this process actually assembled: the
    /// committer's limits, the tenant's projector, the content endpoint and
    /// the very tool list `tools/list` serves.
    async fn describe(
        &self,
        runtime: &TenantRuntime,
        principal: &Principal,
        source: &Source<'_>,
        at_least: Option<&engram_contract::Position>,
    ) -> Result<engram_contract::DescribeResult, ReadError> {
        let model_limits = &runtime.writer.model().limits;
        let content = self.runtime.content.as_ref();
        let limits = ServiceLimits {
            text_body_bytes: model_limits.text_body_bytes,
            media_bytes: model_limits.media_bytes,
            media_put_bytes: content.map(|face| face.put_limit),
            part_bytes: content.and_then(|face| std::num::NonZeroU64::new(face.uploads.part_bytes)),
            upload_seconds: content.map(|face| face.uploads.kept_for.as_secs()),
            range_bytes: self.runtime.range_limit,
            sources_per_item: model_limits.sources_per_item,
            list_limit: engram_data::read::MAX_LIMIT,
            search_limit: engram_data::search::MAX_LIMIT,
            group_batches: std::num::NonZeroU64::new(engram_data::offset::wire(
                self.runtime.group_limit,
            ))
            .unwrap_or(std::num::NonZeroU64::MIN),
            graph_elements: positive(engram_data::offset::wire(GRAPH_ELEMENTS)),
            node_key_bytes: positive(engram_data::offset::wire(engram_kernel::KEY_BYTES)),
            type_fields: positive(engram_data::offset::wire(engram_kernel::FIELDS_PER_TYPE)),
            walk_depth: positive(engram_data::walk::MAX_DEPTH),
            walk_edges: positive(engram_data::read::MAX_LIMIT),
            edits_per_call: positive(engram_data::offset::wire(EDITS_PER_CALL)),
            changes_limit: positive(CHANGES_LIMIT),
            changes_wait_ms: CHANGES_WAIT_MS,
            locate_versions: positive(LOCATE_VERSIONS),
            version_records: positive(engram_data::revision::RECORDS_PER_VERSION),
            edit_window: positive(engram_data::revision::EDIT_WINDOW),
        };
        let service = ServiceInfo {
            name: "engram".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            contract: "engram/v1".to_owned(),
        };
        let keys = self.key_status(runtime, &principal.tenant, source).await?;
        let wiring = Wiring {
            service: &service,
            limits: &limits,
            plan: &self.runtime.plan,
            keyword: runtime.projector.as_deref(),
            log: runtime.log.as_ref(),
            keys: &keys,
            content_base: content.map(|face| face.base.as_str()),
            writer: runtime.writer.holds_lease(),
        };
        let caller = CallerInfo {
            tenant: principal.tenant.clone(),
            subject: principal.subject.clone(),
            verbs: principal
                .tenant_verbs()
                .into_iter()
                .filter_map(|verb| match verb {
                    Verb::Read => Some(CallerVerb::Read),
                    Verb::Write => Some(CallerVerb::Write),
                    Verb::Define | Verb::Erase | Verb::Share => None,
                })
                .collect(),
            kind: Some(match principal.identity.kind {
                Kind::Human => CallerInfoKind::Human,
                Kind::Agent => CallerInfoKind::Agent,
                Kind::Service => CallerInfoKind::Service,
                Kind::Operator => CallerInfoKind::Operator,
            }),
            groups: principal.identity.actor.groups.iter().cloned().collect(),
            on_behalf_of: principal
                .identity
                .on_behalf_of
                .as_ref()
                .map(|party| party.name.clone()),
            reads: vec![reads_in(source).await?],
        };
        let tools: Vec<ToolSummary> = Self::tool_schemas()
            .iter()
            .map(|tool| ToolSummary {
                name: tool.name.to_string(),
                summary: first_sentence(tool.description.as_deref().unwrap_or_default()).to_owned(),
            })
            .collect();
        describe(source, &caller, &wiring, &tools, at_least).await
    }
}

/// The kind an `item_list` request filters by, as the read face names it.
/// Answer where a range of one version of a text is in a later one.
async fn locate_range(
    source: &Source<'_>,
    request: ItemLocateRequest,
) -> Result<Value, BoundaryError> {
    answered(
        item_locate(
            source,
            &request.item_id,
            &request.version,
            &request.range,
            request.to_version.as_ref(),
            request.at_least.as_ref(),
        )
        .await,
    )
}

fn kind_filter(kind: engram_contract::ItemListRequestKind) -> engram_data::ItemKind {
    match kind {
        engram_contract::ItemListRequestKind::Text => engram_data::ItemKind::Text,
        engram_contract::ItemListRequestKind::Media => engram_data::ItemKind::Media,
    }
}

/// The first sentence of a tool description: up to the first full stop that
/// ends a sentence, or the whole text when there is none.
fn first_sentence(text: &str) -> &str {
    text.find(". ").map_or(text, |end| &text[..=end])
}

/// A read face answer on the wire: the served shape, or the face's named
/// refusal carrying the read face's code.
fn answered<T: serde::Serialize>(result: Result<T, ReadError>) -> Result<Value, BoundaryError> {
    result
        .map(|served| to_value(&served))
        .map_err(|error| BoundaryError::Named(error.code, error.message))
}

/// Answer one read of structure: the types, one node or edge, the nodes of
/// a type, or a walk along edges.
async fn read_structure(
    source: &Source<'_>,
    tool: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    match tool {
        "model_read" => model::read(source, arguments).await,
        "type_list" => {
            let request: TypeListRequest = parse(arguments)?;
            answered(list_types(source.view, source.scope, request.at_least.as_ref()).await)
        }
        "node_read" => {
            let request: NodeReadRequest = parse(arguments)?;
            answered(
                read_node(
                    source,
                    &request.node,
                    request.version.as_ref(),
                    request.at_least.as_ref(),
                )
                .await,
            )
        }
        "node_list" => {
            let request: NodeListRequest = parse(arguments)?;
            answered(
                list_nodes(
                    source.view,
                    source.scope,
                    &request.type_,
                    request.key_prefix.as_ref().map(|prefix| prefix.as_str()),
                    request.cursor.as_ref().map(|cursor| cursor.as_str()),
                    request.limit.map(std::num::NonZero::get),
                    request.at_least.as_ref(),
                )
                .await,
            )
        }
        "graph_walk" => {
            let request: GraphWalkRequest = parse(arguments)?;
            let asked = Walk {
                from: &request.from,
                edge_types: &request.edge_types,
                direction: request.direction,
                depth: request.depth.map(std::num::NonZero::get),
                limit: request.limit.map(std::num::NonZero::get),
            };
            answered(walk(source.view, source.scope, asked, request.at_least.as_ref()).await)
        }
        _ => Err(unknown_tool(tool)),
    }
}

/// A limit as the contract reports it. The limits are positive constants;
/// one that were zero would still report the least the contract admits.
fn positive(limit: u64) -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(limit).unwrap_or(std::num::NonZeroU64::MIN)
}

fn unknown_tool(tool: &str) -> BoundaryError {
    BoundaryError::InvalidRequest(format!("unknown tool `{tool}`"))
}

/// A request's `derived_from` as an envelope's payload carries it: the
/// request's own data. What the schema cannot rule out is refused here,
/// before the kernel: a claim with no sources and a range whose start lies
/// after its end.
fn claim_of(derived_from: Option<DerivedFrom>) -> Result<Option<Value>, BoundaryError> {
    let Some(claim) = derived_from else {
        return Ok(None);
    };
    if claim.sources.is_empty() {
        return Err(BoundaryError::InvalidRequest(
            "`derived_from.sources` must name at least one source".to_owned(),
        ));
    }
    for source in &claim.sources {
        if source
            .range
            .as_ref()
            .is_some_and(|range| range.start > range.end)
        {
            return Err(reversed("range"));
        }
        if source.at.as_ref().is_some_and(|at| at.start > at.end) {
            return Err(reversed("at"));
        }
    }
    serde_json::to_value(&claim)
        .map(Some)
        .map_err(|error| BoundaryError::InvalidRequest(error.to_string()))
}

/// A text payload: the form's own field, and the claim when one was made.
fn text_payload(form: &str, field: &str, text: String, claim: Option<Value>) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("form".to_owned(), Value::String(form.to_owned()));
    payload.insert(field.to_owned(), Value::String(text));
    if let Some(claim) = claim {
        payload.insert("derivation".to_owned(), claim);
    }
    Value::Object(payload)
}

/// A payload that also names the item the caller read at the path, when
/// the caller named one.
fn naming(mut payload: Value, item: Option<ItemId>) -> Value {
    if let (Some(item), Some(members)) = (item, payload.as_object_mut()) {
        members.insert("item".to_owned(), Value::String(item.into()));
    }
    payload
}

fn reversed(field: &str) -> BoundaryError {
    BoundaryError::InvalidRequest(format!("`{field}` starts after it ends"))
}

/// The write one write tool's arguments ask for: a registered kind by its
/// name and the payload as data. The kernel reads the payload; nothing here
/// knows a kind's own types.
fn write_of(tool: &str, arguments: Value) -> Result<Write, BoundaryError> {
    match tool {
        "text_write" => {
            let request: TextPutRequest = parse(arguments)?;
            let claim = claim_of(request.derived_from)?;
            Ok(Write {
                kind: "text_put",
                at: At::Path(request.path),
                payload: naming(
                    text_payload("text", "body", request.body, claim),
                    request.item_id,
                ),
                based_on: request.based_on,
                operation_id: request.operation_id,
            })
        }
        "text_append" => {
            let request: TextAppendRequest = parse(arguments)?;
            let claim = claim_of(request.derived_from)?;
            Ok(Write {
                kind: "text_append",
                at: At::Path(request.path),
                payload: text_payload("text_append", "addition", request.addition, claim),
                based_on: None,
                operation_id: request.operation_id,
            })
        }
        "media_write" => {
            let request: MediaPutRequest = parse(arguments)?;
            Ok(Write {
                kind: "media_put",
                at: At::Path(request.path),
                payload: json!({
                    "form": "media",
                    "media_type": request.media_type,
                    "size": request.size,
                    "digest": request.digest,
                    "title": request.title,
                }),
                based_on: request.based_on,
                operation_id: request.operation_id,
            })
        }
        "item_move" => {
            let request: ItemMoveRequest = parse(arguments)?;
            Ok(Write {
                kind: "item_move",
                at: At::Path(request.from),
                payload: naming(json!({ "form": "move", "to": request.to }), request.item_id),
                based_on: request.based_on,
                operation_id: request.operation_id,
            })
        }
        "item_delete" => {
            let request: ItemDeleteRequest = parse(arguments)?;
            // A path with an identifier deletes the item at the path, and
            // only when it is the one the identifier names.
            let (at, named) = match (request.path, request.item_id) {
                (Some(path), named) => (At::Path(path), named),
                (None, Some(item_id)) => (At::Item(item_id), None),
                (None, None) => {
                    return Err(BoundaryError::InvalidRequest(
                        "supply `path`, `item_id`, or both".to_owned(),
                    ));
                }
            };
            Ok(Write {
                kind: "item_delete",
                at,
                payload: naming(json!({ "form": "delete" }), named),
                based_on: request.based_on,
                operation_id: request.operation_id,
            })
        }
        "item_erase" => {
            let request: ItemEraseRequest = parse(arguments)?;
            // Exactly one address: the item at a path, or the item an
            // identifier names.
            let at = match (request.path, request.item_id) {
                (Some(path), None) => At::Path(path),
                (None, Some(item_id)) => At::Item(item_id),
                _ => {
                    return Err(BoundaryError::InvalidRequest(
                        "supply exactly one of `path` or `item_id`".to_owned(),
                    ));
                }
            };
            Ok(Write {
                kind: "item_erase",
                at,
                payload: json!({ "form": "erase" }),
                based_on: request.based_on,
                operation_id: request.operation_id,
            })
        }
        other => Err(unknown_tool(other)),
    }
}

/// Run one search in the mode the request names; keyword is the default.
async fn search(
    runtime: &TenantRuntime,
    source: &Source<'_>,
    request: &SearchRequest,
) -> Result<Value, BoundaryError> {
    let (view, scope, tenant) = (source.view, source.scope, source.tenant);
    let mode = request.mode.unwrap_or(SearchRequestMode::Keyword);
    if mode == SearchRequestMode::Literal && request.match_.is_some() {
        return Err(BoundaryError::InvalidRequest(
            "match applies to keyword mode only".to_owned(),
        ));
    }
    let limit = request.limit.map_or(10, std::num::NonZero::get);
    let result = match mode {
        SearchRequestMode::Literal => {
            search_literal(
                view,
                scope,
                &LiteralQuery {
                    text: request.query.to_string(),
                    prefix: request.prefix.clone(),
                    origin: request.origin,
                    cursor: request.cursor.clone(),
                    limit,
                },
                request.at_least.as_ref(),
            )
            .await
        }
        SearchRequestMode::Keyword => {
            let Some(projector) = &runtime.projector else {
                return Err(BoundaryError::Named(
                    ErrorCode::Unsupported,
                    "no keyword index provider is installed; literal mode is available".to_owned(),
                ));
            };
            search_keyword(
                view,
                scope,
                projector,
                tenant,
                &KeywordRequest {
                    text: request.query.to_string(),
                    all_terms: request.match_ != Some(SearchRequestMatch::Any),
                    prefix: request.prefix.clone(),
                    origin: request.origin,
                    cursor: request.cursor.clone(),
                    limit,
                },
                request.at_least.as_ref(),
            )
            .await
        }
    };
    answered(result)
}

/// Parse the address of a read. A path names the current item there; an
/// item id names an item for good, optionally at one version. Every other
/// combination is refused here, so the read face only ever sees an address
/// that means one thing.
fn address(
    path: Option<engram_contract::Path>,
    item_id: Option<ItemId>,
    version: Option<engram_contract::Version>,
) -> Result<Address, BoundaryError> {
    match (path, item_id, version) {
        (Some(path), None, None) => Ok(Address::Path(path)),
        (None, Some(item_id), version) => Ok(Address::Item { item_id, version }),
        (Some(_), Some(_), _) => Err(BoundaryError::InvalidRequest(
            "address the item by path or by item_id, not both".to_owned(),
        )),
        (Some(_), None, Some(_)) => Err(BoundaryError::InvalidRequest(
            "a version is addressed by item_id, not by path".to_owned(),
        )),
        (None, None, _) => Err(BoundaryError::InvalidRequest(
            "address the item by path or by item_id".to_owned(),
        )),
    }
}

/// Parse a tool's arguments into its request type; a malformed request is
/// refused by name.
fn parse<T: serde::de::DeserializeOwned>(arguments: Value) -> Result<T, BoundaryError> {
    serde_json::from_value(arguments)
        .map_err(|error| BoundaryError::InvalidRequest(error.to_string()))
}

/// What a one-item write addresses.
enum At {
    /// The item at a path; a write there may create it.
    Path(engram_contract::Path),
    /// A node or an edge, by its identifier.
    Item(ItemId),
}

/// One write as a tool asks for it.
struct Write {
    kind: &'static str,
    at: At,
    payload: Value,
    based_on: Option<engram_contract::Version>,
    operation_id: Option<engram_contract::OperationId>,
}

/// Hand a batch to the tenant's writer for `principal`. A batch whose
/// changes the caller's grants do not reach is refused as at the boundary:
/// `no_grant`, saying whose grant fell short.
async fn settle(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    operation: Option<engram_contract::OperationId>,
    envelopes: Vec<Envelope>,
) -> Result<Answer, BoundaryError> {
    let answer = runtime
        .writer
        .settle_in(
            domain,
            operation,
            &Batch { envelopes },
            &access::caller(principal),
        )
        .await;
    match answer {
        Answer::NoGrant { message } => Err(BoundaryError::Named(ErrorCode::NoGrant, message)),
        answer => Ok(answer),
    }
}

/// Frame a write as a one-envelope batch and hand it to the tenant's commit
/// coordinator. The coordinator's answer travels back unchanged.
async fn commit_one(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    tool: &str,
    write: Write,
) -> Result<Value, BoundaryError> {
    let subject = principal.subject.as_str();
    let envelope = Envelope {
        kind: write.kind.to_owned(),
        target: match write.at {
            At::Path(path) => Target::Path {
                path,
                item_id: minted(runtime)?,
            },
            At::Item(item_id) => Target::Item { item_id },
        },
        payload: write.payload,
        based_on: write.based_on,
        attribution: attribution(subject, tool),
    };
    let answer = settle(
        runtime,
        principal,
        domain,
        write.operation_id,
        vec![envelope],
    )
    .await?;
    Ok(to_value(&engram_contract::SubmitResult::from(answer)))
}

/// How often a read that waits for a change looks again by itself: a group
/// another process committed is not announced to this one.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// Read a page of the change feed. When the caller asked to wait and there
/// is nothing after its position yet, wait for a group to land and read
/// again, until there is a change to return or the time is up.
async fn feed(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: ChangesRequest = parse(arguments)?;
    let wait = request.wait_ms.unwrap_or(0);
    if wait > CHANGES_WAIT_MS {
        return Err(BoundaryError::Named(
            ErrorCode::LimitTooLarge,
            format!("wait_ms {wait} is over the ceiling {CHANGES_WAIT_MS}"),
        ));
    }
    let tenant = &principal.tenant;
    let prefix = request.prefix.map(String::from);
    let asked = Asked {
        since: request.since.as_ref(),
        prefix: prefix.as_deref(),
        limit: request.limit.map(std::num::NonZero::get),
    };
    // Taken before the first read: a group that lands after this is seen
    // as a change, so the wait below cannot sleep through it.
    let mut landed = runtime.writer.landed();
    let deadline = Instant::now() + Duration::from_millis(wait);
    loop {
        let page = {
            let view = open_view(runtime, tenant).await?;
            let scope = read_scope(view.as_ref(), principal, domain).await?;
            let source = Source {
                tenant,
                view: view.as_ref(),
                log: runtime.log.as_ref(),
                keyring: runtime.keyring.as_ref(),
                scope: &scope,
            };
            changes(&source, asked).await
        };
        let nothing_yet = matches!(
            &page,
            Ok(ChangesResult::Served { changes, partial: false, .. }) if changes.is_empty()
        );
        let left = deadline.saturating_duration_since(Instant::now());
        if !nothing_yet || left.is_zero() {
            return answered(page);
        }
        let step = left.min(LOOK_AGAIN);
        if matches!(timeout(step, landed.changed()).await, Ok(Err(_))) {
            // This process has no writer to announce anything.
            sleep(step).await;
        }
    }
}

/// The most edits one `text_edit` carries.
const EDITS_PER_CALL: usize = 64;

/// Change parts of a text: one envelope that targets the item by its
/// identifier and carries the edits as the request gave them. The kernel
/// reads them; the answer says where each one landed.
async fn edit_text(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: TextEditRequest = parse(arguments)?;
    if request.edits.is_empty() {
        return Err(BoundaryError::InvalidRequest(
            "`edits` must hold at least one edit".to_owned(),
        ));
    }
    if request.edits.len() > EDITS_PER_CALL {
        return Err(BoundaryError::Named(
            ErrorCode::LimitTooLarge,
            format!(
                "`edits` holds {} edits; one call carries at most {EDITS_PER_CALL}",
                request.edits.len()
            ),
        ));
    }
    let claim = claim_of(request.derived_from)?;
    let mut payload = serde_json::Map::new();
    payload.insert("form".to_owned(), Value::String("text_edit".to_owned()));
    payload.insert("edits".to_owned(), to_value(&request.edits));
    if let Some(claim) = claim {
        payload.insert("derivation".to_owned(), claim);
    }
    let envelope = Envelope {
        kind: "text_edit".to_owned(),
        target: Target::Item {
            item_id: request.item_id,
        },
        payload: Value::Object(payload),
        based_on: Some(request.based_on),
        attribution: attribution(&principal.subject, "text_edit"),
    };
    let answer = settle(
        runtime,
        principal,
        domain,
        request.operation_id,
        vec![envelope],
    )
    .await?;
    Ok(to_value(&edit_result(answer)))
}

/// A span of the new version as the wire says where an edit's text is: the
/// range it occupies, or the point where text was only taken out.
fn place(span: engram_kernel::edit::Span) -> Place {
    match span.end.checked_sub(1) {
        Some(end) if end >= span.start => Place::Range(PlacedRange {
            start: span.start,
            end,
        }),
        _ => Place::Point(PlacedPoint { before: span.start }),
    }
}

/// An edit's answer in the shape `text_edit` gives.
fn edit_result(answer: Answer) -> TextEditResult {
    let no_item = || TextEditResult::NotServable {
        code: ErrorCode::Internal,
        message: "the edit settled no item".to_owned(),
    };
    let item = |settled: &[RecordedSettled]| {
        settled.iter().find_map(|settled| match settled {
            RecordedSettled::Item { item_id, version } => Some((item_id.clone(), version.clone())),
            RecordedSettled::Type { .. } => None,
        })
    };
    let receipt = |receipt: engram_data::record::RecordedReceipt, landed: Vec<Landed>| {
        let (item_id, version) = item(&receipt.settled)?;
        Some(EditReceipt {
            position: receipt.position,
            operation_id: receipt.operation_id,
            item_id,
            version,
            placed: landed
                .into_iter()
                .next()
                .unwrap_or_default()
                .into_iter()
                .map(place)
                .collect(),
            warnings: receipt.warnings,
        })
    };
    match answer {
        Answer::Applied {
            receipt: applied,
            landed,
        } => receipt(applied, landed)
            .map_or_else(no_item, |receipt| TextEditResult::Applied { receipt }),
        Answer::Replayed { receipt: replayed } => receipt(replayed, Vec::new())
            .map_or_else(no_item, |receipt| TextEditResult::Replayed { receipt }),
        Answer::Unchanged { settled, position } => {
            item(&settled).map_or_else(no_item, |(item_id, version)| TextEditResult::Unchanged {
                item_id,
                version,
                position,
            })
        }
        Answer::Rejected { violations } => {
            let rejection = Rejection::from(violations);
            TextEditResult::Rejected {
                violations: rejection.violations,
                buckets: rejection.buckets,
                violations_total: Some(rejection.total),
            }
        }
        Answer::Conflict {
            code,
            message,
            details,
        } => TextEditResult::Conflict {
            code,
            message,
            details,
        },
        Answer::NotServable { code, message } => TextEditResult::NotServable { code, message },
        Answer::NoGrant { message } => TextEditResult::NotServable {
            code: ErrorCode::NoGrant,
            message,
        },
    }
}

/// An identifier for an item a write may create.
fn minted(runtime: &TenantRuntime) -> Result<ItemId, BoundaryError> {
    ItemId::try_from(runtime.writer.mint_item_id())
        .map_err(|error| BoundaryError::InvalidRequest(error.to_string()))
}

/// The most nodes and edges one graph write carries.
const GRAPH_ELEMENTS: usize = 200;

fn end_of(end: NodeRef) -> Ref {
    match end {
        NodeRef::ItemRef(by_id) => Ref::Item(by_id.id),
        NodeRef::KeyRef(by_key) => Ref::Key {
            node_type: by_key.type_.to_string(),
            key: by_key.key.to_string(),
        },
    }
}

/// The payload of a node or an edge: its fields as given, and the claim
/// when one was made.
fn structure_payload(
    form: &str,
    fields: &[Field],
    derived_from: Option<DerivedFrom>,
) -> Result<Value, BoundaryError> {
    let mut payload = serde_json::Map::new();
    payload.insert("form".to_owned(), Value::String(form.to_owned()));
    payload.insert("fields".to_owned(), to_value(&fields));
    if let Some(claim) = claim_of(derived_from)? {
        payload.insert("derivation".to_owned(), claim);
    }
    Ok(Value::Object(payload))
}

/// Write nodes and edges: one batch, an envelope per element, nodes first
/// and each list in the order given. The batch lands whole or not at all.
async fn write_graph(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: GraphWriteRequest = parse(arguments)?;
    let nodes = request.nodes.len();
    let total = nodes + request.edges.len();
    if total == 0 {
        return Err(BoundaryError::InvalidRequest(
            "a graph write carries at least one node or edge".to_owned(),
        ));
    }
    if total > GRAPH_ELEMENTS {
        return Err(BoundaryError::Named(
            ErrorCode::LimitTooLarge,
            format!("the call carries {total} elements; at most {GRAPH_ELEMENTS} go in one call"),
        ));
    }
    let mut envelopes = Vec::with_capacity(total);
    for node in request.nodes {
        envelopes.push(Envelope {
            kind: "node_put".to_owned(),
            target: Target::Key {
                node_type: node.type_.to_string(),
                key: node.key.to_string(),
                item_id: minted(runtime)?,
            },
            payload: structure_payload("node", &node.fields, node.derived_from)?,
            based_on: None,
            attribution: attribution(&principal.subject, "graph_write"),
        });
    }
    for edge in request.edges {
        envelopes.push(Envelope {
            kind: "edge_put".to_owned(),
            target: Target::Ends {
                edge_type: edge.type_.to_string(),
                from: end_of(edge.from),
                to: end_of(edge.to),
                item_id: minted(runtime)?,
            },
            payload: structure_payload("edge", &edge.fields, edge.derived_from)?,
            based_on: None,
            attribution: attribution(&principal.subject, "graph_write"),
        });
    }
    let answer = settle(runtime, principal, domain, request.operation_id, envelopes).await?;
    Ok(to_value(&graph_result(answer, nodes)))
}

/// What each element settled on, split back into the call's two lists.
fn written(settled: Vec<RecordedSettled>, nodes: usize) -> (Vec<Written>, Vec<Written>) {
    let mut all: Vec<Written> = settled
        .into_iter()
        .filter_map(|settled| match settled {
            RecordedSettled::Item { item_id, version } => Some(Written { item_id, version }),
            RecordedSettled::Type { .. } => None,
        })
        .collect();
    let edges = all.split_off(nodes.min(all.len()));
    (all, edges)
}

/// A graph write's answer in the shape `graph_write` gives.
fn graph_result(answer: Answer, nodes: usize) -> GraphWriteResult {
    let receipt = |receipt: engram_data::record::RecordedReceipt| {
        let (nodes, edges) = written(receipt.settled, nodes);
        GraphReceipt {
            position: receipt.position,
            operation_id: receipt.operation_id,
            nodes,
            edges,
            warnings: receipt.warnings,
        }
    };
    match answer {
        Answer::Applied {
            receipt: applied, ..
        } => GraphWriteResult::Applied {
            receipt: receipt(applied),
        },
        Answer::Replayed { receipt: replayed } => GraphWriteResult::Replayed {
            receipt: receipt(replayed),
        },
        Answer::Unchanged { settled, position } => {
            let (nodes, edges) = written(settled, nodes);
            GraphWriteResult::Unchanged {
                nodes,
                edges,
                position,
            }
        }
        Answer::Rejected { violations } => {
            let rejection = Rejection::from(violations);
            GraphWriteResult::Rejected {
                violations: rejection.violations,
                buckets: rejection.buckets,
                violations_total: Some(rejection.total),
            }
        }
        Answer::Conflict {
            code,
            message,
            details,
        } => GraphWriteResult::Conflict {
            code,
            message,
            details,
        },
        Answer::NotServable { code, message } => GraphWriteResult::NotServable { code, message },
        Answer::NoGrant { message } => GraphWriteResult::NotServable {
            code: ErrorCode::NoGrant,
            message,
        },
    }
}

/// Declare a type: one envelope that targets the type by name and carries
/// the declaration as data. The answer names the type the declaration left
/// standing; how it reads now is taken from current state.
async fn declare_type(
    runtime: &TenantRuntime,
    principal: &Principal,
    domain: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: TypeDefineRequest = parse(arguments)?;
    let envelope = Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: request.name.to_string(),
        },
        payload: json!({
            "form": "type",
            "kind": request.kind,
            "fields": request.fields,
            "from": request.from,
            "to": request.to,
        }),
        based_on: None,
        attribution: attribution(&principal.subject, "type_define"),
    };
    let answer = settle(
        runtime,
        principal,
        domain,
        request.operation_id,
        vec![envelope],
    )
    .await?;
    let view = open_view(runtime, &principal.tenant).await?;
    let result = type_result(view.as_ref(), domain, answer)
        .await
        .map_err(|error| BoundaryError::Named(error.code, error.message))?;
    Ok(to_value(&result))
}

/// A declaration's answer in the shape `type_define` gives.
async fn type_result(
    view: &dyn StateView,
    domain: &str,
    answer: Answer,
) -> Result<TypeDefineResult, ReadError> {
    fn standing(settled: &[RecordedSettled]) -> Result<(&RecordedType, u64), ReadError> {
        settled
            .iter()
            .find_map(|settled| match settled {
                RecordedSettled::Type {
                    type_,
                    schema_version,
                    ..
                } => Some((type_, *schema_version)),
                RecordedSettled::Item { .. } => None,
            })
            .ok_or_else(|| ReadError {
                code: ErrorCode::Internal,
                message: "the declaration settled no type".to_owned(),
            })
    }
    Ok(match answer {
        Answer::Applied { receipt, .. } => {
            let (kept, schema_version) = standing(&receipt.settled)?;
            TypeDefineResult::Applied {
                receipt: TypeReceipt {
                    type_: type_as_it_stands(view, domain, kept).await?,
                    schema_version,
                    position: receipt.position,
                    operation_id: receipt.operation_id,
                    warnings: receipt.warnings,
                },
            }
        }
        Answer::Replayed { receipt } => {
            let (kept, schema_version) = standing(&receipt.settled)?;
            TypeDefineResult::Replayed {
                receipt: TypeReceipt {
                    type_: type_as_it_stands(view, domain, kept).await?,
                    schema_version,
                    position: receipt.position,
                    operation_id: receipt.operation_id,
                    warnings: receipt.warnings,
                },
            }
        }
        Answer::Unchanged { settled, position } => {
            let (kept, schema_version) = standing(&settled)?;
            TypeDefineResult::Unchanged {
                type_: type_as_it_stands(view, domain, kept).await?,
                schema_version,
                position,
            }
        }
        Answer::Rejected { violations } => {
            let rejection = Rejection::from(violations);
            TypeDefineResult::Rejected {
                violations: rejection.violations,
                buckets: rejection.buckets,
                violations_total: Some(rejection.total),
            }
        }
        Answer::Conflict {
            code,
            message,
            details,
        } => TypeDefineResult::Conflict {
            code,
            message,
            details,
        },
        Answer::NotServable { code, message } => TypeDefineResult::NotServable { code, message },
        Answer::NoGrant { message } => TypeDefineResult::NotServable {
            code: ErrorCode::NoGrant,
            message,
        },
    })
}

fn attribution(subject: &str, tool: &str) -> Attribution {
    let occurred_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_else(
            |_| "unix:0".to_owned(),
            |elapsed| format!("unix:{}", elapsed.as_secs()),
        );
    Attribution {
        initiated_by: subject.to_owned(),
        intent: format!("tool:{tool}"),
        occurred_at,
        parent_tx: None,
    }
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_else(
        |error| json!({"error": {"code": "internal", "message": error.to_string()}}),
    )
}

impl ServerHandler for EngramMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }

    // Listing reads nothing, so the answer is ready at once.
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        std::future::ready(Ok(ListToolsResult {
            tools: Self::tool_schemas(),
            ..Default::default()
        }))
    }

    // A refusal is a tool result the caller can read, so the protocol-level
    // answer is always `Ok`.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let outcome = match self.principal(&context) {
            Ok(principal) => self.dispatch(&principal, &request.name, arguments).await,
            Err(error) => Err(error),
        };
        Ok(match outcome {
            Ok(result) => {
                CallToolResult::success(vec![ContentBlock::text(result.to_string())]).into()
            }
            Err(error) => tool_error(&error),
        })
    }
}

fn tool_error(error: &BoundaryError) -> CallToolResponse {
    let body = to_value(&error.to_error());
    CallToolResult::error(vec![ContentBlock::text(body.to_string())]).into()
}

#[cfg(test)]
mod tests {
    //! The face's part of admitting a claim: what the schema cannot rule out
    //! is refused here as `invalid_request`, before the kernel sees it.

    use super::*;

    fn parsed(claim: Value) -> Result<Option<Value>, BoundaryError> {
        let derived_from: DerivedFrom = serde_json::from_value(claim).unwrap();
        claim_of(Some(derived_from))
    }

    fn source(extra: &Value) -> Value {
        let mut source = json!({"item_id": "item-1", "version": 2});
        source
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        source
    }

    fn refused(result: Result<Option<Value>, BoundaryError>) -> String {
        match result {
            Err(BoundaryError::InvalidRequest(message)) => message,
            other => panic!("expected invalid_request, got {other:?}"),
        }
    }

    #[test]
    fn no_claim_is_no_derivation() {
        assert!(claim_of(None).unwrap().is_none());
    }

    #[test]
    fn a_claim_with_no_sources_is_refused() {
        let message = refused(parsed(
            json!({"kind": "ocr", "processor": "me", "sources": []}),
        ));
        assert!(message.contains("at least one source"), "{message}");
    }

    #[test]
    fn a_reversed_range_or_at_is_refused() {
        for (extra, field) in [
            (
                json!({"range": {"unit": "ms", "start": 9, "end": 3}}),
                "`range`",
            ),
            (json!({"at": {"start": 4, "end": 1}}), "`at`"),
        ] {
            let claim = json!({"kind": "ocr", "processor": "me", "sources": [source(&extra)]});
            let message = refused(parsed(claim));
            assert!(message.contains(field), "{message}");
        }
    }

    /// The claim travels as the request's own data: nothing is renamed or
    /// dropped on the way into an envelope, and the kernel reads it there.
    #[test]
    fn a_claim_travels_into_the_envelope_unit_for_unit() {
        let sources: Vec<Value> = ["bytes", "ms", "pages"]
            .iter()
            .map(|unit| source(&json!({"range": {"unit": unit, "start": 1, "end": 2}, "at": {"start": 0, "end": 0}})))
            .collect();
        let sent = json!({"kind": "transcript", "processor": "whisper", "sources": sources});
        let claim = parsed(sent.clone()).unwrap().unwrap();
        assert_eq!(claim, sent);

        let envelope = Envelope {
            kind: "text_put".to_owned(),
            target: Target::Path {
                path: engram_contract::Path::try_from("a.md").unwrap(),
                item_id: ItemId::try_from("item-9").unwrap(),
            },
            payload: text_payload("text", "body", "x".to_owned(), Some(claim)),
            based_on: None,
            attribution: Attribution {
                initiated_by: "t".to_owned(),
                intent: "t".to_owned(),
                occurred_at: "unix:1".to_owned(),
                parent_tx: None,
            },
        };
        let request = engram_kernel::canonical_request(&envelope).unwrap();
        for unit in ["bytes", "ms", "pages"] {
            let range = format!(
                r#""range":{{"unit":"{unit}","start":1,"end":2}},"at":{{"start":0,"end":0}}"#
            );
            assert!(request.contains(&range), "{request}");
        }
        assert!(request.starts_with(r#"{"kind":"text_put","path":"a.md","payload":{"form":"text","body":"x","derivation":{"kind":"transcript","processor":"whisper","#), "{request}");
    }

    // --- the session instructions (F-3) -----------------------------------

    /// True when `name` stands in the text as a word of its own, not as a
    /// piece of a longer identifier or word.
    fn names(text: &str, name: &str) -> bool {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| word == name)
    }

    fn face(tokens: &str) -> EngramMcp {
        // No tool is called on this face, so the plan names a backend
        // without saying anything of it.
        let files = engram_data::composition::Planned {
            name: "files".to_owned(),
            path: None,
            declaration: engram_data::composition::BackendDeclaration {
                kind: "file",
                roles: &[],
                guarantees: &[],
                capabilities: &[],
                shared_across_processes: false,
                conformance: &[],
                purges: &[],
                baseline: false,
            },
        };
        let plan = Plan {
            log: files.clone(),
            state: files.clone(),
            content: None,
            sidebands: Vec::new(),
            keys: files,
        };
        let runtime = Runtime::new(BTreeMap::new(), plan);
        EngramMcp::new(Arc::new(runtime), Tokens::from_json(tokens).unwrap())
    }

    #[test]
    fn the_instructions_name_every_tool_on_the_face() {
        let missing: Vec<_> = EXPOSED_TOOLS
            .iter()
            .filter(|tool| !names(INSTRUCTIONS, tool))
            .collect();
        assert!(
            missing.is_empty(),
            "not named in the instructions: {missing:?}"
        );
    }

    #[test]
    fn the_instructions_fit_in_two_kib() {
        assert!(INSTRUCTIONS.len() <= 2048, "{} bytes", INSTRUCTIONS.len());
        assert_ne!(INSTRUCTIONS.trim(), "");
    }

    #[test]
    fn every_session_gets_the_same_instructions() {
        let one = face(r#"{"tokens":{"a":{"tenant":"t1","subject":"x","verbs":["read"]}}}"#);
        let two = face(r#"{"tokens":{"b":{"tenant":"t2","subject":"y","verbs":["write"]}}}"#);
        let first = one.get_info().instructions;
        assert_eq!(first.as_deref(), Some(INSTRUCTIONS));
        assert_eq!(two.get_info().instructions, first);
        assert_eq!(
            one.get_info().instructions,
            first,
            "asking again changes nothing"
        );
    }
}
