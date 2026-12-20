//! `engramd export --out <dir>`: one-way export of each tenant's current
//! readable content into plain files under `<dir>/<tenant>/<domain>/`.
//!
//! Texts are written at their path under `items/`, original media bytes are
//! decrypted and streamed to their path under `items/`, and declared types,
//! live nodes, and live edges are written one JSON object per line in
//! `types.jsonl`, `nodes.jsonl`, and `edges.jsonl`. Deleted and erased items
//! are omitted.
//!
//! The command is read-only: it runs beside a serving process, takes no
//! lease, sets no mark, and writes nothing to the data root. It folds each
//! tenant's log into an in-memory state view (so a tenant's current state
//! must fit in memory), refuses tenants under maintenance, and writes an
//! `export.json` completion manifest last so a partial export is never
//! mistaken for a finished one.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Component, Path, PathBuf};

use engram_contract::{Digest, TenantId};
use engram_data::domain;
use engram_data::graph;
use engram_data::keyring::Keyring;
use engram_data::keys;
use engram_data::media;
use engram_data::ports::{BlobStore, StateView};
use engram_data::reclaim;
use engram_data::state::{self, ItemKind};
use engram_data::structure::{self, StructKind};
use engram_kernel::{SYSTEM_DOMAIN, Schema};
use serde::Serialize;

use crate::backup::{blobs_of, open};
use crate::commands::flag_value;
use crate::home::Startup;

const EXPORT_MANIFEST: &str = "export.json";

#[derive(Serialize)]
struct ExportManifest {
    tenants: Vec<TenantSummary>,
}

#[derive(Serialize)]
struct TenantSummary {
    tenant: String,
    position: u64,
    texts: usize,
    media: usize,
    types: usize,
    nodes: usize,
    edges: usize,
}

/// Export every tenant configured under `startup` into `--out <dir>`.
///
/// # Errors
/// Missing `--out`, non-empty target directory, tenant under maintenance,
/// unsafe path, or a store/key read error.
pub async fn export(startup: &Startup, args: &[String]) -> Result<(), String> {
    let out = flag_value(args, "--out")
        .map(PathBuf::from)
        .ok_or_else(|| "usage: engramd export --out <dir>".to_owned())?;
    ensure_empty_dir(&out)?;
    let opened = open(startup).await?;
    let blobs = blobs_of(&opened.assembled)?;
    let mut summaries = Vec::new();
    for tenant in &opened.tenants {
        let log = opened.assembled.log.as_ref();
        if let Some(reason) = log
            .maintenance(tenant)
            .await
            .map_err(|error| format!("cannot read the mark of {tenant:?}: {error:?}"))?
        {
            return Err(format!(
                "{tenant:?} is under maintenance and is not exported: {reason}"
            ));
        }
        let (head, view) = reclaim::fold_read_only(tenant, log, &opened.keyring)
            .await
            .map_err(|error| format!("{tenant:?}: {error}"))?;
        let tenant_dir = safe_segment(&out, tenant.as_str(), "tenant")?;
        let counts =
            export_tenant(tenant, view.as_ref(), blobs, &opened.keyring, &tenant_dir).await?;
        println!(
            "{tenant:?} exported at position {}: {} texts, {} media, {} types, {} nodes, {} edges",
            head.0, counts.texts, counts.media, counts.types, counts.nodes, counts.edges
        );
        summaries.push(TenantSummary {
            tenant: tenant.to_string(),
            position: head.0,
            texts: counts.texts,
            media: counts.media,
            types: counts.types,
            nodes: counts.nodes,
            edges: counts.edges,
        });
    }
    let manifest_bytes = serde_json::to_vec_pretty(&ExportManifest { tenants: summaries })
        .map_err(|error| format!("cannot encode export manifest: {error}"))?;
    write_atomic(&out.join(EXPORT_MANIFEST), &manifest_bytes)?;
    sync_dir(&out)?;
    Ok(())
}

#[derive(Default)]
struct Counts {
    texts: usize,
    media: usize,
    types: usize,
    nodes: usize,
    edges: usize,
}

fn ensure_empty_dir(dir: &Path) -> Result<(), String> {
    match fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(format!(
                    "ExportNotEmpty: {} is not empty; choose an empty directory",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(dir)
            .map_err(|create| format!("cannot make {}: {create}", dir.display())),
        Err(error) => Err(format!("cannot read {}: {error}", dir.display())),
    }
}

/// Resolve a single directory component (tenant or domain) directly under `root`.
fn safe_segment(root: &Path, name: &str, label: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) => Ok(root.join(part)),
        _ => Err(format!(
            "export {label} {name:?} is not a single safe path segment"
        )),
    }
}

/// Resolve an item's relative path beneath `root`, refusing any parent
/// traversal or absolute prefix.
fn safe_under(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    let mut pushed = false;
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => {
                path.push(part);
                pushed = true;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "export path {relative:?} escapes its target directory"
                ));
            }
        }
    }
    if !pushed {
        return Err(format!("export path {relative:?} names no file"));
    }
    Ok(path)
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    File::open(dir)
        .and_then(|handle| handle.sync_all())
        .map_err(|error| format!("cannot sync {}: {error}", dir.display()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("export path {} has no parent directory", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot make {}: {error}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let staging = parent.join(format!(".{name}.partial"));
    let written = (|| -> Result<(), String> {
        let mut file = File::create(&staging)
            .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", staging.display()))
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }
    fs::rename(&staging, path)
        .map_err(|error| format!("cannot move {} into place: {error}", path.display()))
}

fn write_jsonl(path: &Path, lines: &[String]) -> Result<(), String> {
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    write_atomic(path, &bytes)
}

async fn export_tenant(
    tenant: &TenantId,
    view: &dyn StateView,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    root: &Path,
) -> Result<Counts, String> {
    fs::create_dir_all(root).map_err(|error| format!("cannot make {}: {error}", root.display()))?;
    let mut counts = Counts::default();
    let domains = domain::list(view)
        .await
        .map_err(|error| format!("cannot list domains of {tenant:?}: {error:?}"))?;

    let mut schemas: BTreeMap<String, Schema> = BTreeMap::new();
    for domain_name in &domains {
        let domain_dir = safe_segment(root, domain_name, "domain")?;
        fs::create_dir_all(&domain_dir)
            .map_err(|error| format!("cannot make {}: {error}", domain_dir.display()))?;
        let schema = state::schema(view, domain_name)
            .await
            .map_err(|error| format!("cannot read schema of {domain_name:?}: {error:?}"))?;
        let mut type_lines = Vec::new();
        let mut declared: Vec<_> = schema
            .types
            .iter()
            .filter(|decl| !decl.name.starts_with('_'))
            .collect();
        declared.sort_by(|left, right| left.name.cmp(&right.name));
        for decl in declared {
            let count = state::type_count(view, domain_name, decl.number)
                .await
                .map_err(|error| format!("cannot read count of {}: {error:?}", decl.name))?;
            let described = graph::describe_type(&schema, decl, count).map_err(|error| {
                format!("cannot describe type {}: {}", decl.name, error.message)
            })?;
            let line = serde_json::to_string(&described)
                .map_err(|error| format!("cannot encode type {}: {error}", decl.name))?;
            type_lines.push(line);
            counts.types += 1;
        }
        write_jsonl(&domain_dir.join("types.jsonl"), &type_lines)?;
        schemas.insert(domain_name.clone(), schema);
    }

    export_items(tenant, view, blobs, keyring, &schemas, root, &mut counts).await?;
    export_structures(view, &schemas, root, &mut counts).await?;
    Ok(counts)
}

async fn export_items(
    tenant: &TenantId,
    view: &dyn StateView,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    schemas: &BTreeMap<String, Schema>,
    root: &Path,
    counts: &mut Counts,
) -> Result<(), String> {
    let entries = state::scan_all(view, keys::items())
        .await
        .map_err(|error| format!("cannot scan items of {tenant:?}: {error:?}"))?;
    for (key, bytes) in entries {
        let Some(item_id) = keys::item_of(&key) else {
            continue;
        };
        let entry = state::item_entry(&bytes)
            .map_err(|error| format!("cannot decode item {item_id:?}: {error:?}"))?;
        if entry.deleted {
            continue;
        }
        let domain_name = entry.domain.as_str();
        if !schemas.contains_key(domain_name) {
            return Err(format!(
                "item {item_id:?} is in domain {domain_name:?}, which the tenant does not list"
            ));
        }
        let items_root = safe_segment(root, domain_name, "domain")?.join("items");
        let target = safe_under(&items_root, entry.path.as_str())?;
        match entry.kind {
            ItemKind::Text => {
                let body = state::body(view, &item_id)
                    .await
                    .map_err(|error| format!("cannot read body of {item_id:?}: {error:?}"))?
                    .unwrap_or_default();
                write_atomic(&target, body.as_bytes())?;
                counts.texts += 1;
            }
            ItemKind::Media => {
                let media_meta = entry.media.as_ref().ok_or_else(|| {
                    format!(
                        "media item {item_id:?} at {} has no media metadata",
                        entry.path.as_str()
                    )
                })?;
                let digest = Digest::try_from(media_meta.digest.clone())
                    .map_err(|error| format!("invalid digest on {item_id:?}: {error}"))?;
                stream_media_to_file(
                    blobs,
                    keyring,
                    view,
                    tenant,
                    &digest,
                    media_meta.size,
                    &target,
                    entry.path.as_str(),
                    &item_id,
                )
                .await?;
                counts.media += 1;
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "streaming one media item into its atomic file destination"
)]
async fn stream_media_to_file(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    view: &dyn StateView,
    tenant: &TenantId,
    digest: &Digest,
    size: u64,
    target: &Path,
    item_path: &str,
    item_id: &engram_contract::ItemId,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("export path {} has no parent directory", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot make {}: {error}", parent.display()))?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("media");
    let staging = parent.join(format!(".{name}.partial"));
    let file = File::create(&staging)
        .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
    let mut writer = BufWriter::new(file);
    let streamed = media::read_into(blobs, keyring, view, tenant, digest, size, &mut writer)
        .await
        .map_err(|error| {
            format!("cannot read media bytes of {item_path} ({item_id:?}): {error:?}")
        });
    if let Err(error) = streamed {
        drop(writer);
        let _ = fs::remove_file(&staging);
        return Err(error);
    }
    let file = writer
        .into_inner()
        .map_err(|error| format!("cannot flush {}: {}", staging.display(), error.error()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", staging.display()))?;
    drop(file);
    fs::rename(&staging, target)
        .map_err(|error| format!("cannot move {} into place: {error}", target.display()))
}

struct JsonlSink {
    staging: PathBuf,
    target: PathBuf,
    writer: BufWriter<File>,
}

impl JsonlSink {
    fn open(target: PathBuf) -> Result<Self, String> {
        let parent = target
            .parent()
            .ok_or_else(|| format!("export path {} has no parent directory", target.display()))?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot make {}: {error}", parent.display()))?;
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("jsonl");
        let staging = parent.join(format!(".{name}.partial"));
        let file = File::create(&staging)
            .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
        Ok(Self {
            staging,
            target,
            writer: BufWriter::new(file),
        })
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .map_err(|error| format!("cannot write {}: {error}", self.staging.display()))
    }

    fn finish(self) -> Result<(), String> {
        let file = self.writer.into_inner().map_err(|error| {
            format!("cannot flush {}: {}", self.staging.display(), error.error())
        })?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", self.staging.display()))?;
        drop(file);
        fs::rename(&self.staging, &self.target)
            .map_err(|error| format!("cannot move {} into place: {error}", self.target.display()))
    }
}

async fn export_structures(
    view: &dyn StateView,
    schemas: &BTreeMap<String, Schema>,
    root: &Path,
    counts: &mut Counts,
) -> Result<(), String> {
    let mut node_sinks: BTreeMap<String, JsonlSink> = BTreeMap::new();
    let mut edge_sinks: BTreeMap<String, JsonlSink> = BTreeMap::new();
    for domain_name in schemas.keys() {
        let domain_dir = safe_segment(root, domain_name, "domain")?;
        node_sinks.insert(
            domain_name.clone(),
            JsonlSink::open(domain_dir.join("nodes.jsonl"))?,
        );
        edge_sinks.insert(
            domain_name.clone(),
            JsonlSink::open(domain_dir.join("edges.jsonl"))?,
        );
    }

    let entries = state::scan_all(view, keys::structures())
        .await
        .map_err(|error| format!("cannot scan structures: {error:?}"))?;
    for (key, _) in entries {
        let Some(item_id) = keys::structure_of(&key) else {
            continue;
        };
        let Some(entry) = structure::entry(view, &item_id)
            .await
            .map_err(|error| format!("cannot decode structure {item_id:?}: {error:?}"))?
        else {
            continue;
        };
        if entry.deleted {
            continue;
        }
        let domain_name = entry.domain.as_str();
        if domain_name == SYSTEM_DOMAIN {
            continue;
        }
        let Some(schema) = schemas.get(domain_name) else {
            return Err(format!(
                "structure {item_id:?} is in domain {domain_name:?}, which the tenant does not list"
            ));
        };
        let is_internal = schema
            .types
            .iter()
            .find(|decl| decl.number == entry.type_number)
            .is_some_and(|decl| decl.name.starts_with('_'));
        if is_internal {
            continue;
        }
        let wire = graph::graph_item_of(schema, &item_id, &entry)
            .map_err(|error| format!("cannot render structure {item_id:?}: {}", error.message))?;
        let line = serde_json::to_string(&wire)
            .map_err(|error| format!("cannot encode structure {item_id:?}: {error}"))?;
        match entry.kind {
            StructKind::Node => {
                if let Some(sink) = node_sinks.get_mut(domain_name) {
                    sink.write_line(&line)?;
                    counts.nodes += 1;
                }
            }
            StructKind::Edge => {
                if let Some(sink) = edge_sinks.get_mut(domain_name) {
                    sink.write_line(&line)?;
                    counts.edges += 1;
                }
            }
        }
    }

    for sink in node_sinks.into_values() {
        sink.finish()?;
    }
    for sink in edge_sinks.into_values() {
        sink.finish()?;
    }
    Ok(())
}
