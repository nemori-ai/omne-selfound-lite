---
name: engram
description: How to use the engram store, the tenant's persistent and versioned text and original media, through the engram MCP endpoint. Read it before storing or looking up anything there.
---
engram is a persistent store for this tenant: text and original media at paths, every change versioned.

Addresses
- A path names the current item. (item_id, version) names one version for good: it still reads after the item is rewritten, moved or deleted.
- Search hits and citations are (item_id, version, byte range).

Tools
Every tool below is served. A host may load tools on demand: a tool search that returns only some of them does not mean the rest are missing. Before you start, look up each tool you will use by its bare name (for example text_write, text_read and search); if one is still not loaded, search for it again by name.
- describe: what is available now: tools, limits, how fresh each index is. Call it when unsure.
- text_write: create a text item or replace its whole body. text_append: add to the end of an existing text item; it does not create one.
- text_read, item_list, item_history: read by path or by (item_id, version); list by prefix; list an item's versions.
- media_write, media_stat, media_read: keep original bytes (audio, image, PDF) and fetch them by range.
- search: find passages by keyword or by literal text.
- item_move, item_delete: rename; delete (earlier versions stay readable).
- item_lineage: what an item was derived from and what was derived from it, and whether each source has changed since.
- type_define, type_list, graph_write: declare a node or edge type and its fields; list the types; then write nodes and edges of them, each pointing back at the items it was drawn from.
- node_read, node_list, graph_walk: read one node or edge; list the nodes of a type; follow edges from an item for a few steps.

Writing back what you worked out
- When text comes from other items (a transcript, an OCR pass, a summary, a conclusion), pass derived_from with each source's item_id and version, taken from the read or search result you used.
- A write that returns applied, replayed or unchanged is stored. rejected, conflict and not_servable are not; the result says why.
