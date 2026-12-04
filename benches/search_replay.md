# Search replay

The synthetic fixture has 234 records and 31 queries. It shares 16 records and
11 queries with the `embedding_models` benchmark. Each query labels one expected
record. The fixture covers identifier boundaries, rare keywords, metadata filters,
and score cutoffs. In the beyond-embedding-window case, the detail appears after
the model's input limit.

## Running

Supply prebuilt `memlite` executables, baseline first. The runner does not build
or select those executables. Set each experimental arm's private environment in
its `env` object; repeating the same executable with different options is fine.
For the historical comparison, build `1.1.1` for the semantic baseline and
`72371ddc` for the literal-first build.

```sh
MEMLITE_REPLAY_ARMS='[
  {"name":"semantic","binary":"/absolute/path/to/semantic/memlite"},
  {"name":"literal-first","binary":"/absolute/path/to/literal-first/memlite"}
]' cargo bench --bench search_replay
```

Supply separately named arms for pure cosine, gains 0.3 through 0.7 with and
without the whole-query unit, and RRF when those binaries or private options are
available. The runner inherits global environment, then applies an arm's `env`
only to its child. It always supplies its own project, database directory and
model. Run again with `MEMLITE_EMBEDDING_MODEL=bge-m3` for the second model;
default is `bge-small-en-v1.5`. `MEMLITE_EMBEDDING_CACHE_DIR` selects a shared
cache if needed. Only uncached model downloads need network access.

The first arm seeds a fresh temporary store over MCP, then shuts down. Every arm
opens its own temporary copy, including any durable WAL sidecar. No arm opens
the seed directory. Set `MEMLITE_REPLAY_SNAPSHOT` to a **new** directory to save
that seed for later runs, or point to an existing runner-owned snapshot of the
same fixture, size and model. Keep saved snapshots offline and unchanged; don't
point this at a live or independently generated database. With no arms set, the
runner only checks fixture size, the common tag and label references.

## Output

JSON lines contain rank and ordered row identifiers for every query at limits 1,
3, 10 and 100. Delta is baseline rank minus arm rank, so positive is better;
`null` means one or both ranks were outside the requested limit. `filtered_exact`
passes a common tag on every row, forcing exact cosine candidate retrieval
without changing the eligible set. `diskann_unfiltered` passes no metadata
filter. Both use `min_confidence=0.8`. Candidate retrieval and final rank are
separate: the binaries still apply their own ranking. Check lines verify
metadata filters, both score cutoffs, limits, deduplication and consistent MCP
wire distances for overlapping results. Class lines report Recall@10, top-three
hit rate and MRR@10 at limit 10, separately for each mode and class. No pooled
score or automated ranking gate.

For cost only, set `MEMLITE_REPLAY_ROWS=1000` or `10000` with **release** arms.
The larger fixture extends the same prefix with short telemetry records. Each
case reports warm stdio median and nearest-rank p95 in milliseconds; seeding,
startup and warm-up are excluded. `MEMLITE_REPLAY_COST_SAMPLES` defaults to 25
per case. Use a distinct saved snapshot path per size and model.
