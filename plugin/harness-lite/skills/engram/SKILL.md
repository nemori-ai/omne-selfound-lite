---
name: engram
description: How to use the engram store, the tenant's persistent and versioned text and original media, through the engram MCP endpoint. Read it before storing or looking up anything there.
---
engram is a persistent store: text and original media at paths, every change versioned.

Addresses
- A path names the current item. (item_id, version) names one version for good, through rewrites and moves.
- Search hits and citations are (item_id, version, byte range).
- Domains split a tenant's paths and types; tools take an optional domain, default if none.

Tools
If a tool search shows only some tools below, look each up by its bare name (e.g. text_write), again if not loaded.
- describe: the tools, limits and index freshness. Call it when unsure.
- text_write: create a text item or replace its body. text_append: add to an existing one's end; it creates none.
- text_edit: change parts of a text by item_id and the version you read, keeping others' changes.
- text_read, item_list, item_history, search: read by path or (item_id, version); list by prefix; list versions; keyword or literal search.
- media_write, media_stat, media_read: keep original bytes (audio, image, PDF); read by range.
- item_move, item_delete: rename; delete (old versions stay readable).
- item_lineage: an item's sources and derived items, and whether each source changed.
- changes: what changed since a log position. item_locate: where an old version's range is now.
- type_define, type_list, graph_write: declare a node or edge type; list types; write nodes and edges citing sources.
- node_read, node_list, graph_walk: read a node or edge; list a type's nodes; follow edges from an item.
- access_grant, access_list: share a verb on a scope or take it back; list grants.
- domain_create, model_read, model_change: create a domain; read its definition; change it by changeset.

Writing back what you worked out
- Text drawn from other items (transcript, OCR, summary): pass derived_from with each source's item_id and version.
- applied, replayed or unchanged means stored; rejected, conflict and not_servable mean not, and say why.
- If a path you were asked to write is refused (no_grant), write to one the refusal names instead of stopping; say which.
