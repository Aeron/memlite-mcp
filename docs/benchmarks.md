# Benchmarks

MemLite has three Criterion suites for embedding models, MCP tool round trips,
and result encoding. Run commands from the repository root with the selected
models already cached.

Reference results below come from a sequential run on November 3, 2026, on an
Apple M1 Max with 10 cores and 64 GiB RAM, macOS 27.2 arm64, and Rust 1.99.1.
All four models were cached before the run. Timings are Criterion's central
estimates from one run, not fixed performance guarantees.

## Hybrid search replay

The [search replay](../benches/search_replay.md) runs three builds against
copies of the same database. The semantic baseline ranks cosine candidates by
word overlap. The literal-first build puts full-query text matches first. Hybrid
search combines cosine rank with text rank. The 234-record fixture has 31 labeled
queries. The replay tests limits of 1, 3, 10, and 100 with an exact cosine scan
forced by a shared tag and with unfiltered DiskANN.

### Ranking results

The table gives Recall@10, top-three hit rate, and mean reciprocal rank at 10
(MRR@10), in that order. Each cell compares the semantic baseline with hybrid
search using filtered exact cosine. With DiskANN, hybrid search also kept the
baseline's top-three and top-ten semantic hits and found the same lexical targets
as the exact scan.

| Class | `bge-small-en-v1.5` | `bge-m3` |
|---|---|---|
| Paraphrase | 1.00 / 1.00 / 1.000 unchanged | 1.00 / 1.00 / 1.000 unchanged |
| Cross-lingual | 0.50 / 0.25 / 0.278 to 0.75 / 0.25 / 0.311 | 1.00 / 0.50 / 0.348 to 1.00 / 1.00 / 0.708 |
| Long-context paraphrase | 0 / 0 / 0 to 1.00 / 1.00 / 0.444 | 0 / 0 / 0 to 1.00 / 1.00 / 0.500 |
| Collision below limit | 1.00 / 1.00 / 1.000 unchanged | 1.00 / 1.00 / 1.000 unchanged |
| Collision above limit | 1.00 / 1.00 / 1.000 unchanged | 1.00 / 1.00 / 0.500 unchanged |
| Pasted literal | 0.20 / 0 / 0.037 to 1.00 / 1.00 / 0.650 | 0.20 / 0.10 / 0.117 to 1.00 / 1.00 / 0.600 |
| Prose with a literal | 0 / 0 / 0 to 1.00 / 0.50 / 0.333 | 0 / 0 / 0 to 1.00 / 0.50 / 0.333 |
| Rare keyword | 0 / 0 / 0 to 1.00 / 1.00 / 0.500 | 0 / 0 / 0 to 1.00 / 1.00 / 0.500 |
| Detail beyond embedding window | 0 / 0 / 0 to 1.00 / 0 / 0.250 | 0 / 0 / 0 to 1.00 / 0 / 0.250 |
| Short query | 0 / 0 / 0 to 1.00 / 1.00 / 0.833 | 0 / 0 / 0 to 1.00 / 1.00 / 0.667 |
| Embedded NUL literal | 0 / 0 / 0 to 1.00 / 1.00 / 0.500 | 1.00 / 1.00 / 1.000 unchanged |

Hybrid search uses reciprocal rank fusion with an offset of 60. A result can
score in either ranking or in both. The text ranking adds weights for verified
matches. Each weight is `ln((C + 1) / df)`, where `df` is the document frequency
from the text lookup and `C` is the candidate cap.

At higher gains, the distance-boost prototype ranked the topic collision
answers lower with `bge-m3`. The reserved-slot variant needed those gains to
find answers to prose queries, and it still missed one of two. The literal-first
build put every pasted literal first, but missed both prose lookups and pushed
the token refresh answer out of the top 10. Hybrid search put both collision
answers in the top two on both models.

With `bge-small-en-v1.5`, one cross-lingual answer still missed the top 10. A
pasted literal found at limit 10 did not always appear at limit 1. The replay
also checked metadata filters, both score cutoffs, duplicate results, and
consistent cosine distances. On a copy of a 322-row project database, all three
builds found the expected memory at rank 3 for a bare issue identifier with the
default limit.

### Release build timings

The December 4, 2026 run used an Apple M1 Max, macOS 27.2 arm64, Rust 1.92,
and a cached `bge-small-en-v1.5` model. Each cell gives the median and
nearest-rank p95 in milliseconds over 25 calls to a running `memlite serve`
process. All builds used the same stored embeddings at each size.

| Rows | Query | Semantic baseline | Literal-first | Hybrid |
|---:|---|---:|---:|---:|
| 1,000 | No match | 16.12 / 16.96 | 16.80 / 17.90 | 17.27 / 20.25 |
| 1,000 | Common match | 15.09 / 16.25 | 13.14 / 13.73 | 16.09 / 18.11 |
| 1,000 | Two characters | 12.76 / 13.22 | 14.53 / 15.35 | 14.59 / 16.25 |
| 1,000 | Long paste | 202.18 / 209.42 | 253.64 / 262.94 | 207.16 / 210.38 |
| 1,000 | Filtered | 11.51 / 11.77 | 12.58 / 12.98 | 12.16 / 12.38 |
| 10,000 | No match | 18.60 / 20.55 | 19.65 / 21.46 | 20.36 / 21.92 |
| 10,000 | Common match | 17.78 / 20.80 | 37.42 / 39.49 | 19.04 / 21.09 |
| 10,000 | Two characters | 14.31 / 19.27 | 23.07 / 28.30 | 22.88 / 25.23 |
| 10,000 | Long paste | 204.35 / 207.53 | 295.76 / 304.76 | 210.24 / 212.03 |
| 10,000 | Filtered | 13.41 / 13.62 | 16.56 / 16.83 | 14.33 / 14.95 |

At both sizes, median times for no-match, common-match, and filtered queries
were within 10% of the semantic baseline. The two-character query needs a
content scan. At 10,000 rows its median rose from 14.31 ms to 22.88 ms. For long
pastes, search looks up a short prefix in the trigram index and checks the full
query against a limited number of candidates. Filtered search skips the second
fetch if the cosine scan already covered every eligible row.

After backfill, the two indexed builds had identical database sizes. Compared
with schema 1, they were about 0.8% larger at 1,000 rows and 0.6% larger at 10,000.
At 10,000 rows, the first `tool stats` call took about 711 ms in both indexed
builds, the median of five runs. For a 3 KiB memory, the two median and p95 store
timings were 205.65 / 230.88 ms and 208.92 / 238.02 ms over 25 alternating
calls. Hybrid uses the existing trigram index and reuses stored embeddings.

## Embedding models

Source: [embedding_models.rs](../benches/embedding_models.rs). The suite compares
local FastEmbed inference across the four supported models.

### Running it

The default runs `bge-small-en-v1.5`:

```sh
cargo bench --bench embedding_models -- --noplot
```

Select models or compare all four:

```sh
EMBEDDING_BENCH_MODELS=bge-small-en-v1.5,bge-base-en-v1.5 cargo bench --bench embedding_models -- --noplot
EMBEDDING_BENCH_MODELS=all cargo bench --bench embedding_models -- --noplot
```

`EMBEDDING_BENCH_CACHE_DIR` overrides the default OS cache directory under
`memlite-mcp`. The suite loads one model at a time.

### Workload and metrics

The quality corpus has 16 synthetic memories and 11 labeled queries. Four queries
test English paraphrases, four test cross-lingual retrieval, and three test details
placed after repeated unrelated context. Each query has one relevant memory.

Recall@1 and recall@3 report how often that memory appears in the first one or
three results. MRR is its mean reciprocal rank. The cosine margin is the mean
relevant-memory score minus the strongest non-relevant score. Quality scores use
raw cosine ranking, without MemLite's database retrieval or keyword rerank.

Criterion measures one short query and a batch of 32 short memories, with ten
samples, a two-second warmup, and a ten-second measurement target. Model loading
and initial quality embeddings happen before timing. The suite calls FastEmbed
with `embed(inputs, None)`. Production caps batches by model, so M3's batch-32
result does not represent its production batches of eight.

All models use FastEmbed's default 512-token limit. The long-context fixture tests
that limit, not M3's advertised 8192-token window.

### Results

#### Latency and throughput

| Model | Single query | Queries/s | Batch of 32 | Memories/s |
|---|---:|---:|---:|---:|
| `bge-small-en-v1.5` | 7.1193 ms | 140.46 | 152.80 ms | 209.42 |
| `bge-base-en-v1.5` | 13.824 ms | 72.336 | 497.08 ms | 64.376 |
| `bge-large-en-v1.5` | 38.047 ms | 26.284 | 1.5951 s | 20.062 |
| `bge-m3` | 36.779 ms | 27.189 | 1.2770 s | 25.059 |

#### Raw vector footprint

Raw `f32` payload only, without database or vector-index overhead.

| Model | Dimensions | Bytes/vector | MiB/100,000 vectors |
|---|---:|---:|---:|
| `bge-small-en-v1.5` | 384 | 1536 | 146.48 |
| `bge-base-en-v1.5` | 768 | 3072 | 292.97 |
| `bge-large-en-v1.5` | 1024 | 4096 | 390.62 |
| `bge-m3` | 1024 | 4096 | 390.62 |

#### English semantic paraphrases

| Model | Recall@1 | Recall@3 | MRR | Cosine margin |
|---|---:|---:|---:|---:|
| `bge-small-en-v1.5` | 1.000 | 1.000 | 1.000 | 0.1384 |
| `bge-base-en-v1.5` | 1.000 | 1.000 | 1.000 | 0.1519 |
| `bge-large-en-v1.5` | 1.000 | 1.000 | 1.000 | 0.1498 |
| `bge-m3` | 1.000 | 1.000 | 1.000 | 0.1365 |

#### Multilingual cross-lingual retrieval

| Model | Recall@1 | Recall@3 | MRR | Cosine margin |
|---|---:|---:|---:|---:|
| `bge-small-en-v1.5` | 0.250 | 0.500 | 0.424 | -0.0606 |
| `bge-base-en-v1.5` | 0.500 | 0.750 | 0.615 | -0.0401 |
| `bge-large-en-v1.5` | 0.500 | 0.750 | 0.661 | -0.0311 |
| `bge-m3` | 1.000 | 1.000 | 1.000 | 0.0977 |

#### Long-context retrieval

| Model | Recall@1 | Recall@3 | MRR | Cosine margin |
|---|---:|---:|---:|---:|
| `bge-small-en-v1.5` | 0.000 | 0.000 | 0.080 | -0.1536 |
| `bge-base-en-v1.5` | 0.000 | 0.333 | 0.200 | -0.0604 |
| `bge-large-en-v1.5` | 0.000 | 0.000 | 0.111 | -0.0913 |
| `bge-m3` | 0.000 | 0.000 | 0.091 | -0.1014 |

Small was fastest on this workload. M3 retrieved all four multilingual targets at
rank one. No model retrieved a long-context target at rank one. Check models
against representative memories before changing the production default.

## MCP tool round trips

Source: [mcp_tools.rs](../benches/mcp_tools.rs). Each case uses a server subprocess,
stdio JSON-RPC, and a temporary file-backed database. Startup, the MCP handshake,
and corpus seeding happen before timing.

### Running it

The full suite includes search corpora of 100, 1,000, 10,000, and 100,000 memories:

```sh
cargo bench --bench mcp_tools -- --noplot
```

The reference run skips the 100,000-memory case:

```sh
cargo bench --bench mcp_tools -- '^(write/warm|search/n/(100|1000|10000)|list/n100/(full|compact)|tags/n100)$' --noplot
```

The spawned server uses `MEMLITE_EMBEDDING_MODEL`, `MEMLITE_EMBEDDING_CACHE_DIR`,
and `MEMLITE_EMBEDDING_MAX_BATCH_SIZE`. These results use the default Small model.

### Results

| Case | Round-trip latency |
|---|---:|
| `write/warm` | 13.236 ms |
| `search/n/100` | 6.4574 ms |
| `search/n/1000` | 7.2160 ms |
| `search/n/10000` | 7.1155 ms |
| `list/n100/full` | 191.92 us |
| `list/n100/compact` | 181.12 us |
| `tags/n100` | 116.11 us |

Writes store one memory per call. Searches return up to ten results. Lists return
20 rows from 100 memories, with or without full content. Tags aggregate over 100
memories. The seeded corpus repeats eight short texts. These are latency results,
not retrieval-quality scores. The 100,000-memory case remains unmeasured.

## Result encoding

Source: [toon_format.rs](../benches/toon_format.rs). The suite compares compact
JSON and TOON encoding of six fixed structured payloads. It also compares the
production search and list block renderer with two TOON candidates.

### Running it

```sh
cargo bench --bench toon_format -- --noplot
```

### Structured payloads

These are the November 3 reference results for TOON v3.0. Payload construction
happens before timing. Encoding times use microseconds, written as `us`.

| Payload | JSON bytes | TOON bytes | TOON/JSON size | JSON encoding, us | TOON encoding, us |
|---|---:|---:|---:|---:|---:|
| `store_100` | 301 | 301 | 1.000 | 0.65339 | 3.5363 |
| `hubs_20_uniform` | 1915 | 804 | 0.420 | 2.0742 | 17.369 |
| `neighbors_20_uniform` | 2668 | 1926 | 0.722 | 2.2280 | 15.152 |
| `traverse_20_uniform` | 3802 | 2309 | 0.607 | 3.5484 | 26.554 |
| `path_10_uniform` | 1364 | 957 | 0.702 | 1.1918 | 7.7395 |
| `tags_20` | 262 | 242 | 0.924 | 0.40064 | 2.3292 |

TOON was smaller than compact JSON for uniform graph payloads. JSON encoding
was faster in every case.

### Search and list: block text versus TOON v4.1

```sh
cargo bench --locked --bench toon_format -- 'memory_encode/' --quick --noplot
```

The [memory fixtures](../benches/support/memory_formats.rs) cover compact and
full output for default result counts (10 for search, 20 for list), plus one
exact-record fetch. Mixed rows have optional attributes, tags, relations,
references, context, and decay. Uniform rows have the same nested attributes
and no array-valued fields. Both profiles use short prose, multiline Markdown,
code, and Unicode. They are synthetic workloads, not a sample of a live database.

`toon_projected` preserves the block renderer's fields, RFC 3339 dates, and
score precision while keeping metadata structured. `toon_cli` encodes the
existing CLI JSON projection with the normal TOON compactor; it retains epoch
dates, unrounded scores, and additional confidence fields. `json_projected`
encodes the same values as `toon_projected` for reference. TOON round-trip
checks, UTF-8 byte counts, and both `o200k_base` and `cl100k_base` token counts
run outside the timed section. Timings include projection and encoding, not
database, embedding, or transport costs. Sizes cover tool text only, not the
JSON-RPC envelope or model-specific wrappers.

Results from December 1, 2026, on Apple M1 Max, macOS 27.2, and Rust 1.100.1.
The v3.0 control used `serde_toon_format` 0.1.2 alongside 0.2.0 (v4.1) on the
same projected values. Token counts below use `o200k_base`.

| Case | Block bytes | v4.1 bytes | Block tokens | v3.0 tokens | v4.1 tokens | v4.1 vs. block |
|---|---:|---:|---:|---:|---:|---:|
| Mixed compact search (10) | 2,462 | 3,199 | 847 | 1,105 | 1,105 | +30.5% |
| Mixed full search (10) | 4,405 | 5,127 | 1,291 | 1,547 | 1,547 | +19.8% |
| Mixed compact list (20) | 4,892 | 6,358 | 1,701 | 2,184 | 2,184 | +28.4% |
| Mixed full list (20) | 9,123 | 10,555 | 2,678 | 3,158 | 3,158 | +17.9% |
| Mixed exact fetch (1) | 661 | 732 | 176 | 201 | 201 | +14.2% |
| Uniform compact search (10) | 2,146 | 1,455 | 737 | 971 | 605 | -17.9% |
| Uniform full search (10) | 3,795 | 3,080 | 1,118 | 1,348 | 974 | -12.9% |
| Uniform compact list (20) | 3,999 | 2,685 | 1,365 | 1,772 | 1,091 | -20.1% |
| Uniform full list (20) | 7,544 | 6,175 | 2,195 | 2,592 | 1,896 | -13.6% |

`cl100k_base` agreed on the winner in every case. V4.1 folded uniform nested
attributes into a table, saving 27% to 38% of tokens versus v3.0. Mixed rows
still encoded as lists with repeated keys and escaped multiline strings;
counts matched v3.0. Direct CLI TOON also lost in all five mixed cases, using
17% to 39% more `o200k_base` tokens than block text.

For mixed batches, block text took 8 to 19 us, compared with 35 to 73 us for
projected TOON and 30 to 60 us for direct CLI TOON. These are quick-run estimates
for these implementations, not isolated encoder timings.

Keeping block text for general search and list results. TOON v4.1 pays off
where the tool can guarantee uniform rows with scalar fields or uniform nested
objects. Optional metadata and array-valued fields prevent that guarantee for
search and list. This benchmark measures size and rendering cost, not model
comprehension.
