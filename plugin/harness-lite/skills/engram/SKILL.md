---
name: engram
description: How to use the engram store, the tenant's persistent and versioned text and original media, through the engram MCP endpoint. Read it before storing or looking up anything there.
---
engram is a persistent store: text and original media at paths, every change versioned.

Addresses
- A path names the current item. (item_id, version) names one version for good, through rewrites and moves.
- Search hits and citations are (item_id, version, byte range).

Tools
Every tool below is served. If a tool search shows only some, look each up by its bare name (e.g. text_write), again if not loaded.
- describe: the tools, limits and index freshness now. Call it when unsure.
- text_write: create a text item or replace its body. text_append: add to the end of an existing one; it creates none.
- text_edit: change parts of a text by item_id and the version you read; others' changes elsewhere in it are kept. Use it on shared text.
- text_read, item_list, item_history: read by path or by (item_id, version); list by prefix; list an item's versions.
- media_write, media_stat, media_read: keep original bytes (audio, image, PDF) and fetch them by range.
- search: find passages by keyword or literal text.
- item_move, item_delete: rename; delete (earlier versions stay readable).
- item_lineage: an item's sources, what was derived from it, and whether each source changed since.
- changes: what changed after a log position. item_locate: where a range of an older version is now.
- type_define, type_list, graph_write: declare a node or edge type; list types; write nodes and edges citing sources.
- node_read, node_list, graph_walk: read a node or edge; list a type's nodes; follow edges from an item.
- access_grant, access_list: share a verb on a scope or take it back; list grants.

Writing back what you worked out
- When text comes from other items (a transcript, OCR, a summary), pass derived_from with each source's item_id and version, as read or search gave them.
- A write that returns applied, replayed or unchanged is stored. rejected, conflict and not_servable are not; the result says why.
- If a path you were asked to write is refused (no_grant), write to one the refusal names instead of stopping; say which.
