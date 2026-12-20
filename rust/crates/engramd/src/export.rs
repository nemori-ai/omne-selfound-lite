//! `engramd export --out <dir>`: one-way export of each tenant's current
//! readable content into plain files under `<dir>/<tenant>/<domain>/`.
//!
//! Texts are written at their path under `items/`, original media bytes are
//! decrypted and written at their path under `items/`, and declared types,
//! live nodes, and live edges are written one JSON object per line in
//! `types.jsonl`, `nodes.jsonl`, and `edges.jsonl`. Deleted and erased items
//! are omitted. The command is read-only: it runs beside a serving process,
//! takes no lease, sets no mark, and writes nothing to the data root.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use engram_contract::{Digest, TenantId};
use engram_data::domain;
use engram_data::graph;
use engram_data::keyring::Keyring;
use engram_data::keys::{self, DEFAULT_DOMAIN};
use engram_data::media;
use engram_data::ports::{BlobStore, StateView};
use engram_data::reclaim;
use engram_data::state::{self, ItemEntry, ItemKind};
use engram_data::structure::{StructEntry, StructKind};
use engram_kernel::{SYSTEM_DOMAIN, Schema};

use crate::backup::{blobs_of, open};
use crate::commands::flag_value;
use crate::home::Startup;

/// Export every tenant configured under `startup` into `--out <dir>`.
///
/// # Errors
/// Missing `--out`, non-empty target directory, unsafe path, or a store/key
/// read error.
pub async fn export(startup: &Startup, args: &[String]) -> Result<(), String> {
    let out = flag_value(args, "--out")
        .map(PathBuf::from)
        .ok_or_else(|| "usage: engramd export --out <dir>".to_owned())?;
    ensure_empty_dir(&out)?;
    let opened = open(startup).await?;
    let blobs = blobs_of(&opened.assembled)?;
    for tenant in &opened.tenants {
        let log = opened.assembled.log.as_ref();
        let (head, view) = reclaim::fold_read_only(tenant, log, &opened.keyring)
            .await
            .map_err(|error| format!("{tenant:?}: {error}"))?;
        let counts = export_tenant(
            tenant,
            view.as_ref(),
            blobs,
            &opened.keyring,
            &out.join(tenant.as_str()),
        )
        .await?;
        println!(
            "{tenant:?} exported at position {}: {} texts, {} media, {} types, {} nodes, {} edges",
            head.0, counts.texts, counts.media, counts.types, counts.nodes, counts.edges
        );
    }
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

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot make {}: {error}", parent.display()))?;
    }
    let mut file =
        File::create(path).map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", path.display()))
}

fn write_jsonl(path: &Path, lines: &[String]) -> Result<(), String> {
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    write_bytes(path, &bytes)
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
        let domain_dir = root.join(domain_name);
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

    export_items(tenant, view, blobs, keyring, root, &mut counts).await?;
    export_structures(view, &schemas, root, &mut counts).await?;
    Ok(counts)
}

async fn export_items(
    tenant: &TenantId,
    view: &dyn StateView,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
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
        let entry: ItemEntry = serde_json::from_slice(&bytes)
            .map_err(|error| format!("cannot decode item {item_id:?}: {error}"))?;
        if entry.deleted {
            continue;
        }
        let domain_name = if entry.domain.is_empty() {
            DEFAULT_DOMAIN
        } else {
            entry.domain.as_str()
        };
        let items_root = root.join(domain_name).join("items");
        let target = safe_under(&items_root, entry.path.as_str())?;
        match entry.kind {
            ItemKind::Text => {
                let body = state::body(view, &item_id)
                    .await
                    .map_err(|error| format!("cannot read body of {item_id:?}: {error:?}"))?
                    .unwrap_or_default();
                write_bytes(&target, body.as_bytes())?;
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
                let plain =
                    media::read_whole(blobs, keyring, view, tenant, &digest, media_meta.size)
                        .await
                        .map_err(|error| {
                            format!(
                                "cannot read media bytes of {} ({item_id:?}): {error:?}",
                                entry.path.as_str()
                            )
                        })?;
                write_bytes(&target, &plain)?;
                counts.media += 1;
            }
        }
    }
    Ok(())
}

async fn export_structures(
    view: &dyn StateView,
    schemas: &BTreeMap<String, Schema>,
    root: &Path,
    counts: &mut Counts,
) -> Result<(), String> {
    let mut nodes_by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut edges_by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for domain_name in schemas.keys() {
        nodes_by_domain.entry(domain_name.clone()).or_default();
        edges_by_domain.entry(domain_name.clone()).or_default();
    }

    let entries = state::scan_all(view, keys::structures())
        .await
        .map_err(|error| format!("cannot scan structures: {error:?}"))?;
    for (key, bytes) in entries {
        let Some(item_id) = keys::structure_of(&key) else {
            continue;
        };
        let entry: StructEntry = serde_json::from_slice(&bytes)
            .map_err(|error| format!("cannot decode structure {item_id:?}: {error}"))?;
        if entry.deleted {
            continue;
        }
        let domain_name = if entry.domain.is_empty() {
            if Schema::system()
                .types
                .iter()
                .any(|decl| decl.number == entry.type_number)
            {
                SYSTEM_DOMAIN
            } else {
                DEFAULT_DOMAIN
            }
        } else {
            entry.domain.as_str()
        };
        if domain_name == SYSTEM_DOMAIN {
            continue;
        }
        let Some(schema) = schemas.get(domain_name) else {
            continue;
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
                nodes_by_domain
                    .entry(domain_name.to_owned())
                    .or_default()
                    .push(line);
                counts.nodes += 1;
            }
            StructKind::Edge => {
                edges_by_domain
                    .entry(domain_name.to_owned())
                    .or_default()
                    .push(line);
                counts.edges += 1;
            }
        }
    }

    for (domain_name, lines) in nodes_by_domain {
        write_jsonl(&root.join(&domain_name).join("nodes.jsonl"), &lines)?;
    }
    for (domain_name, lines) in edges_by_domain {
        write_jsonl(&root.join(&domain_name).join("edges.jsonl"), &lines)?;
    }
    Ok(())
}
