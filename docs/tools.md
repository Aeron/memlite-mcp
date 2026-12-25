# Tools reference

The server exposes the MCP tools below. See [memory.md](memory.md) for memory
types, typed attributes, trust and decay, relations, and references. See
[CLI reference](cli.md) for direct commands,
[configuration](configuration.md) for storage and model settings, or the
[README](../README.md#usage) for installation.

MCP requests and tool arguments use JSON. `memory_list` and `memory_search`
return deterministic block text with literal prose. Within each block, `tags`
and `refs` are JSON arrays and `relations` is a JSON object, so values can be
copied back without losing commas or other punctuation. Other successful
structured tool content uses the [TOON v4.1 Working Draft](https://toonformat.dev).
Tool-level errors carry plain text. All output formats omit null and empty
collection fields.

Memory types, typed-attribute filters, and traversal directions use enum
schemas. Invalid enum values and out-of-range graph arguments return a tool
result with `isError: true` and plain-text content, not a JSON-RPC
`invalid_params` error. The CLI rejects invalid enums during argument parsing.
Relation kinds remain free-form.

MCP tool operations may pass through an elected shared worker. Proxying does
not change tool schemas or output. A request that overlaps worker failover
can return one transport error. The proxy does not forward a request it
observes as cancelled while waiting for the worker. After forwarding, the
proxy stops waiting and the transport sends cancellation to the worker. That
does not roll back a write. The worker never replays in-flight
requests. Check whether a write took effect before retrying it.

## Direct CLI

Every tool below is also available as `memlite tool <name>`. CLI names
omit the `memory_` prefix. The store command differs: `tool store` stores one
memory per invocation, while MCP `memory_store` accepts 1 to 100 atomic
inserts. See the [CLI reference](cli.md) for commands, options, and flags.

## memory_store

The server embeds 1 to 100 memories in one batch request and inserts them
in one transaction. Inference can split that request into smaller batches
according to the [model batch cap](configuration.md#embedding-models).
All inserts succeed or all fail. The tool returns `{"ids": [...]}` in input
order.

| Parameter | Required | Description |
|---|---|---|
| `items` | yes | Provide an array of 1 to 100 memory objects. |

Each item accepts the following fields.

| Field | Required | Description |
|---|---|---|
| `content` | yes | Provide the full text to embed and store. |
| `memory_type` | yes | Choose one of the eight [memory types](memory.md#memory-types). |
| `summary` | yes | Describe the memory in one sentence for quick recall. The server rejects blank values. |
| `tags` | no | Group memories with category labels, such as `["architecture", "auth"]`. |
| `context` | no | Explain the rationale for this memory. |
| `confidence` | no | Set the initial confidence score in [0, 1]. The default is 1.0. |
| `decay_rate` | no | Set the per-day confidence decay rate in [0, 1]. The default is 0.0. |
| `attrs` | no | Provide type-specific fields. See [typed attrs](memory.md#typed-attrs). |
| `relations` | no | Provide outgoing directed links. See [relations](memory.md#relations). |
| `refs` | no | Provide external references. See [references](memory.md#references). |

## memory_search

Without metadata filters, search uses DiskANN to find candidates by cosine
similarity. With filters, it scans the eligible memories and computes exact
cosine distances. A trigram index can find text matches outside the cosine
list. Search combines both rankings and gives rare matches more weight in the
text ranking. Results follow cosine order when no text matches contribute.

Search trims outer whitespace, ignores ASCII case, and checks word boundaries.
For full-query matches, punctuation and internal whitespace must match. For
example, `ABC-123` does not match `ABC 123` or `ABC-1230`, and `#123` does not
match `owner/repo#123`. If the query has 16 or fewer whitespace-separated terms,
search also checks individual terms. It may retry a term without surrounding
punctuation. Common matches and phrases that take too many checks to verify do
not affect the text ranking. If you miss a result, try the literal alone or
raise `limit`.

Lower `distance` means a closer cosine match, even when results appear out of
distance order. Search applies the same metadata filters and score cutoffs to
both candidate lists before ranking. Each list holds at most four times
`limit`, capped at 400. Each memory appears at most once.

Results include rounded `distance` and `effective_confidence`, RFC 3339
timestamps, folded relations, and an optional compact `freshness` warning.

Each result includes its required summary by default. Pass
`include_content: true` for full context and content. Full results omit the
summary.

| Parameter | Required | Description |
|---|---|---|
| `query` | yes | Provide a natural-language query or literal text, e.g. `src/db/store.rs` or `error: disk full`. |
| `limit` | no | Return at most this many results. The default is 10; the maximum is 100. |
| `max_distance` | no | Keep candidates at or below this cosine distance, from 0 to 2. Omit for no cutoff. |
| `min_confidence` | no | Keep candidates with effective confidence at or above this value, from 0 to 1. Confidence is measured after decay. Omit for no cutoff. |
| `include_content` | no | Include full context and content in each result. The default is false. |
| `tags` | no | Return only memories that carry every given tag. |
| `memory_type` | no | Return only memories of this type. |
| `status`, `severity`, `priority`, `outcome`, `phase` | no | Filter by [typed attrs](memory.md#typed-attrs). |
| `refs_contain` | no | Return only memories with a `refs` entry that contains this literal substring. |

## memory_list

The tool lists memories newest first by creation time or last update time.
It breaks timestamp ties by descending identifier before applying pagination.
It returns block text with RFC 3339 timestamps, folded relations, decay details only
when active, rounded `effective_confidence`, and an optional compact
`freshness` warning.

`include_content` defaults to true. Full output omits the summary. Pass false
for compact selection output, then fetch selected full memories with
`memory_list(ids=[...])`.

| Parameter | Required | Description |
|---|---|---|
| `limit` | no | Return at most this many results per page. The default is 20; the maximum is 100. |
| `offset` | no | Set the zero-based pagination offset. The default is 0. |
| `order_by` | no | Sort by `created_at` (default) or `updated_at`, newest first. Revalidation does not change `updated_at`. |
| `ids` | no | Provide up to 100 exact numeric memory identifiers. The tool omits missing identifiers and uses `order_by`, not input order. |
| `include_content` | no | Include full context and content in each result. The default is true. |
| `tags` | no | Return only memories that carry every given tag. |
| `memory_type` | no | Return only memories of this type. |
| `status`, `severity`, `priority`, `outcome`, `phase` | no | Filter by [typed attrs](memory.md#typed-attrs). |
| `refs_contain` | no | Return only memories with a `refs` entry that contains this literal substring. |

## memory_update

The tool updates any field of a memory in place. Providing `content` triggers
re-embedding. Any update resets the decay clock by setting `last_seen_at` to now.

Pass `""` to clear `context`, `{}` to clear `attrs` or `relations`, and `[]`
to clear `refs`. The server rejects blank summaries. Updates replace the
full `attrs`, `relations`, and `refs` sets rather than merging them.

| Parameter | Required | Description |
|---|---|---|
| `id` | yes | Provide the numeric identifier of the memory to update. |
| `content` | no | Replace the content and trigger re-embedding. |
| `summary` | no | Replace the summary. The server rejects blank values. |
| `tags` | no | Replace the tags. |
| `context` | no | Replace the context. |
| `confidence` | no | Replace the confidence score. The server clamps it to [0, 1]. |
| `decay_rate` | no | Replace the decay rate. The server clamps it to [0, 1]. |
| `memory_type` | no | Replace the type. The server rejects an empty string. |
| `attrs` | no | Replace the full set of typed attributes. |
| `relations` | no | Replace the full set of outgoing relations. |
| `refs` | no | Replace the full set of references. |

## memory_delete

The tool deletes a memory by numeric identifier. It returns
`{deleted: true, id}` when it removes the memory or `{deleted: false, id}`
when the memory does not exist. Set `attrs.status` to `resolved` instead of
deleting memories that provide useful history.

| Parameter | Required | Description |
|---|---|---|
| `id` | yes | Provide the numeric identifier of the memory to delete. |

## memory_revalidate

The tool resets the decay clock on a list of memories by setting
`last_seen_at = now`. It changes no other field and returns the count of
memories it updated. Use it after confirming that multiple memories are
still accurate in the same session.

| Parameter | Required | Description |
|---|---|---|
| `ids` | yes | Provide 1 to 100 numeric identifiers of memories to revalidate. |

## memory_tags

The tool returns all tags as a compact tag-to-count object and takes no
parameters. Call it before `memory_store` to reuse existing tags and keep
tag names consistent.

## memory_neighbors

The tool returns a memory's immediate neighbors in `outgoing` and `incoming`
arrays. Each row contains `id`, `kind`, `memory_type`, and `summary`. Each array
contains up to 250 rows ordered by kind, then memory identifier. The tool sets
`outgoing_truncated` or `incoming_truncated` when that direction has more
matching rows. Fetch selected full memories with `memory_list(ids=[...])`.

| Parameter | Required | Description |
|---|---|---|
| `id` | yes | Provide the numeric identifier of the memory to inspect. |
| `kind` | no | Filter by a relation kind, such as `blocks`. Omit it to include all kinds. |

## memory_traverse

The tool traverses the graph breadth first from a start memory and returns
`{start_id, nodes: [{id, depth, via_kind, memory_type, summary}], edges, truncated}`.
It stops and sets `truncated` if it encounters more than 250 nodes (including
the start) or 500 unique edges within the requested depth.

| Parameter | Required | Description |
|---|---|---|
| `start_id` | yes | Provide the numeric identifier of the start memory. |
| `depth` | no | Limit the breadth-first traversal depth to 1 through 5. The default is 2. |
| `kind` | no | Traverse only edges with this exact kind. |
| `direction` | no | Choose `out`, `in`, or `both`. The default is `out`. |

## memory_path

The tool finds the shortest directed path between two memories by following
outgoing relations. It returns
`{found, path: [{id, via_kind, memory_type, summary}]}`. The path starts at
the source. Each step carries the relation kind used to reach it. When
shortest paths tie, each hop considers edges in source identifier,
destination identifier, and relation kind order.

| Parameter | Required | Description |
|---|---|---|
| `from_id` | yes | Provide the numeric identifier of the start memory. |
| `to_id` | yes | Provide the numeric identifier of the destination memory. |
| `max_hops` | no | Limit how many hops to explore, from 1 through 10. The default is 6. |

## memory_hubs

The tool returns the most connected memories as
`[{id, summary, memory_type, out_degree, in_degree}]`. It adds the incoming
and outgoing relation counts to get each memory's total degree, then orders
memories by total degree from highest to lowest. Use these memories to
orient yourself at the start of a session.

| Parameter | Required | Description |
|---|---|---|
| `top_n` | no | Set how many top hubs to return, from 1 through 50. The default is 10. |

## memory_stats

The tool returns graph-level statistics as
`{total_memories, by_type: {type: count}, total_relations, relation_kinds}`.
It takes no parameters. All counts are global and cover the entire project
database. Use them to check the size and structure of the memory graph.
