# Search replay

The synthetic fixture has 234 records and 31 queries. It shares 16 records and
11 queries with the `embedding_models` benchmark. Each query labels one expected
record. The fixture covers identifier boundaries, rare keywords, metadata
filters, and score cutoffs. One query asks for a detail past the embedding
model's input limit.

## Running

Build a release `memlite` for each version you want to compare. For the
[reported results](../docs/benchmarks.md#hybrid-search-replay), use tag `1.1.1`
for the semantic baseline, commit `72371ddc` for the literal-first build, and
this checkout for hybrid search. List the baseline first. The runner uses the
binaries you provide and does not build them.

```sh
MEMLITE_EMBEDDING_MAX_BATCH_SIZE=8 MEMLITE_REPLAY_ARMS='[
  {"name":"semantic","binary":"/absolute/path/to/semantic/memlite"},
  {"name":"literal-first","binary":"/absolute/path/to/literal-first/memlite"},
  {"name":"hybrid","binary":"/absolute/path/to/hybrid/memlite"}
]' cargo bench --bench search_replay
```

The default model is `bge-small-en-v1.5`. Run again with
`MEMLITE_EMBEDDING_MODEL=bge-m3` to test the second model.
`MEMLITE_EMBEDDING_CACHE_DIR` sets a shared cache. The runner needs network
access only if the model is not cached. The batch cap of eight limits memory
use when embedding long fixture records.

To repeat the prototype sweep, build commit `b1af14aa` with
`--features search-experiment`. Add one named entry per setting. Each entry
can use the same binary with a different `MEMLITE_SEARCH_EXPERIMENT` value in
its `env` object:

- `0` uses cosine only.
- `0.3` through `0.7` apply a gain to the distance score.
- `chunks:0.5` applies a gain without matching the full query.
- `slot:0.5` applies a gain and can move a result that matches every text unit
  into the top three.
- `rrf` uses reciprocal rank fusion.

The runner applies `env` only to the matching process. It sets the project,
database directory, and model itself. The hybrid build does not use the
experiment settings.

## Database copies

The baseline seeds a temporary database over MCP and shuts down. The runner
copies the database and its WAL file, if present, for each build. No tested
build searches the seed database directly.

Set `MEMLITE_REPLAY_SNAPSHOT` to a path that does not exist to save the seed.
Reuse that directory only for the same fixture, row count, and model. Keep
saved snapshots unchanged and do not point the runner at a live database.
Without `MEMLITE_REPLAY_ARMS`, the runner checks the fixture and exits without
starting `memlite`.

## Output

The runner prints JSON lines with the answer's rank and the returned row
identifiers for every query at limits of 1, 3, 10, and 100. Delta subtracts a
build's rank from the baseline rank, so a positive number means the answer
moved up. A `null` delta means at least one build did not return the answer
within the limit.

`filtered_exact` filters by a tag shared by all rows to force exact cosine
retrieval without excluding any rows. `diskann_unfiltered` uses no metadata
filter. Both use `min_confidence=0.8`. Each binary applies its own ranking.
The runner checks metadata filters, both score cutoffs, limits, duplicate
rows, and consistent distances for the same results across builds. It reports
Recall@10, top-three hit rate, and MRR@10 at limit 10 by query class and mode.
It does not pool the scores or fail on ranking changes. A separate `rank_pair`
reports the rank of a buried `quartz` match for `quartz?` before and after
inserting an untagged `metaquartz?` substring collision.

Set `MEMLITE_REPLAY_ROWS=1000` or `10000` with release builds to measure cost
instead of ranking. The larger fixtures append short telemetry records. Each
case reports the median and nearest-rank p95 in milliseconds, excluding seeding,
startup, and warm-up. `MEMLITE_REPLAY_COST_SAMPLES` defaults to 25 calls per
case. Use a different snapshot path for each row count and model.
