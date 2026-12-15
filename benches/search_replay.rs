use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use serde::Deserialize;
use serde_json::{Value, json};

#[path = "support/mcp_client.rs"]
mod mcp_client;
#[path = "support/search_corpus.rs"]
mod search_corpus;
#[path = "support/search_replay_fixture.rs"]
mod search_replay_fixture;

use mcp_client::McpClient;
use search_corpus::{LabeledQuery, long_context_memory};
use search_replay_fixture::{
    CUTOFF_QUERY, ROWS, TAG, fixture, labeled_queries, punctuation_fixture,
};

const PROJECT: &str = "/memlite-search-replay";
const MODEL: &str = "bge-small-en-v1.5";
const MANIFEST: &str = "search-replay-fixture-v2";
const LIMITS: [usize; 4] = [1, 3, 10, 100];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arm {
    name: String,
    binary: PathBuf,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

impl Arm {
    fn start(&self, db_dir: &Path, model: &str) -> McpClient {
        let mut command = Command::new(fs::canonicalize(&self.binary).unwrap_or_else(|error| {
            panic!(
                "arm {} binary {}: {error}",
                self.name,
                self.binary.display()
            )
        }));
        command
            .envs(&self.env)
            .env_remove("MEMLITE_LOG_FILE")
            .args(["--embedding-model", model, "--log-level", "warn"]);
        McpClient::spawn(command, PROJECT, db_dir)
    }
}

fn copy_snapshot(source: &Path, destination: &Path) {
    let files: Vec<_> = fs::read_dir(source)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let databases: Vec<_> = files
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "db"))
        .collect();
    assert_eq!(
        databases.len(),
        1,
        "expected one seeded DB in {}",
        source.display()
    );
    let db = databases[0];
    let wal = db.with_extension("db-wal");
    // Copying durable data only after shutdown; SQLite can rebuild the shared-memory index
    for file in [db, &wal] {
        if file == db || files.contains(file) {
            assert!(
                file.symlink_metadata().unwrap().is_file(),
                "not a regular file: {}",
                file.display()
            );
            fs::copy(file, destination.join(file.file_name().unwrap())).unwrap();
        }
    }
}

fn prepare_snapshot(
    seed: &Path,
    saved: Option<PathBuf>,
    baseline: &Arm,
    model: &str,
    rows: &[Value],
) {
    let manifest = format!("{MANIFEST}\n{PROJECT}\n{model}\n{}\n", rows.len());
    if let Some(path) = saved.as_deref().filter(|path| path.exists()) {
        assert_eq!(
            fs::read_to_string(path.join(MANIFEST)).expect("not a runner-owned snapshot directory"),
            manifest
        );
        copy_snapshot(path, seed);
        return;
    }

    eprintln!(
        "seeding {} rows with {} ({model})",
        rows.len(),
        baseline.name
    );
    let mut client = baseline.start(seed, model);
    let ids: Vec<_> = rows
        .chunks(100)
        .flat_map(|batch| client.store_items(batch))
        .collect();
    assert!(
        ids.into_iter().eq(1..=rows.len() as i64),
        "unexpected fresh database identifiers"
    );
    client.close();
    if let Some(path) = saved {
        fs::create_dir(&path).expect("snapshot directory must not exist");
        copy_snapshot(seed, &path);
        fs::write(path.join(MANIFEST), manifest).unwrap();
    }
}

#[derive(Clone, Copy)]
struct Hit {
    id: usize,
    distance: f64,
    confidence: f64,
}

fn parse_hits(text: &str) -> Vec<Hit> {
    if text == "memories: 0" {
        return Vec::new();
    }
    text.trim_end()
        .split("\n\n")
        .map(|block| {
            let header = block.lines().next().unwrap();
            let mut fields = header.strip_prefix("# ").unwrap().split_whitespace();
            let id = fields.next().unwrap().parse().unwrap();
            let mut score = |key: &str| {
                fields
                    .find_map(|field| field.strip_prefix(key))
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            Hit {
                id,
                distance: score("distance="),
                confidence: score("effective_confidence="),
            }
        })
        .collect()
}

fn search(client: &mut McpClient, args: &Value, rows: &[Value]) -> Vec<Hit> {
    let result = client.call_tool("memory_search", args.clone());
    let hits = parse_hits(result["content"][0]["text"].as_str().unwrap());
    let limit = args["limit"].as_u64().unwrap() as usize;
    assert!(hits.len() <= limit, "too many results: {args}");
    let mut seen = HashSet::new();
    for hit in &hits {
        assert!(
            (1..=rows.len()).contains(&hit.id) && seen.insert(hit.id),
            "unknown or duplicate result {}: {args}",
            hit.id
        );
        let row = &rows[hit.id - 1];
        // Accounting for the MCP wire representation's four distance decimals
        assert!(
            (-0.00005..=args["max_distance"].as_f64().unwrap_or(2.0) + 0.00005)
                .contains(&hit.distance),
            "distance {}: {args}",
            hit.distance
        );
        assert_eq!(hit.confidence, row["confidence"].as_f64().unwrap_or(1.0));
        assert!(
            hit.confidence >= args["min_confidence"].as_f64().unwrap_or(0.0),
            "confidence {}: {args}",
            hit.confidence
        );
    }
    hits
}

fn check_filters(
    client: &mut McpClient,
    arm: &Arm,
    rows: &[Value],
    baseline_max: Option<f64>,
) -> f64 {
    let mut args = json!({"query": CUTOFF_QUERY, "limit": 10, "tags": [TAG, "scope"], "memory_type": "reference", "refs_contain": "bench/scope/"});
    let labels = |hits: &[Hit]| -> Vec<&str> {
        hits.iter()
            .map(|hit| rows[hit.id - 1]["summary"].as_str().unwrap())
            .collect()
    };
    let verify = |case: &str, hits: &[Hit], expected: &[&str]| {
        let actual = labels(hits);
        assert_eq!(
            actual.iter().copied().collect::<HashSet<_>>(),
            expected.iter().copied().collect(),
            "arm {} case {case}",
            arm.name
        );
        println!(
            "{}",
            json!({"type": "check", "arm": arm.name, "case": case, "results": actual})
        );
    };
    let scoped = search(client, &args, rows);
    verify(
        "metadata_filters",
        &scoped,
        &["cutoff-near", "cutoff-low", "cutoff-far"],
    );
    let distance = |name| {
        scoped
            .iter()
            .zip(labels(&scoped))
            .find(|(_, label)| *label == name)
            .unwrap()
            .0
            .distance
    };
    let max =
        baseline_max.unwrap_or_else(|| distance("cutoff-near").midpoint(distance("cutoff-far")));
    assert!(
        distance("cutoff-near") < max && distance("cutoff-far") > max,
        "arm {} lost the cutoff distance gap",
        arm.name
    );

    args["min_confidence"] = json!(0.8);
    verify(
        "min_confidence",
        &search(client, &args, rows),
        &["cutoff-near", "cutoff-far"],
    );
    args.as_object_mut().unwrap().remove("min_confidence");
    args["max_distance"] = json!(max);
    verify(
        "max_distance",
        &search(client, &args, rows),
        &["cutoff-near", "cutoff-low"],
    );
    args["min_confidence"] = json!(0.8);
    args["limit"] = json!(1);
    verify(
        "both_cutoffs_at_limit_1",
        &search(client, &args, rows),
        &["cutoff-near"],
    );

    let ann = search(
        client,
        &json!({"query": CUTOFF_QUERY, "limit": 100, "min_confidence": 0.8, "max_distance": max}),
        rows,
    );
    let actual = labels(&ann);
    assert!(
        actual.contains(&"cutoff-near")
            && !actual.contains(&"cutoff-low")
            && !actual.contains(&"cutoff-far"),
        "arm {} unfiltered cutoffs: {actual:?}",
        arm.name
    );
    println!(
        "{}",
        json!({"type": "check", "arm": arm.name, "case": "unfiltered_cutoffs", "max_distance": max, "results": actual})
    );
    max
}

fn report_quality(
    client: &mut McpClient,
    arm: &Arm,
    rows: &[Value],
    queries: &[LabeledQuery],
    baseline: Option<&[Option<usize>]>,
    distances: &mut HashMap<(usize, usize), f64>,
) -> Vec<Option<usize>> {
    let mut ranks = Vec::new();
    for mode in ["filtered_exact", "diskann_unfiltered"] {
        for limit in LIMITS {
            let mut classes: BTreeMap<&str, Vec<Option<usize>>> = BTreeMap::new();
            for (i, query) in queries.iter().enumerate() {
                let mut args = json!({"query": query.text, "limit": limit, "min_confidence": 0.8});
                if mode == "filtered_exact" {
                    args["tags"] = json!([TAG]);
                }
                let hits = search(client, &args, rows);
                for hit in &hits {
                    let distance = distances.entry((i, hit.id)).or_insert(hit.distance);
                    assert!(
                        (*distance - hit.distance).abs() <= 0.0001 + f64::EPSILON,
                        "arm {} changed distance for {} on {:?}: {} -> {}",
                        arm.name,
                        hit.id,
                        query.text,
                        distance,
                        hit.distance
                    );
                }
                let rank = hits
                    .iter()
                    .position(|hit| rows[hit.id - 1]["summary"] == query.relevant)
                    .map(|index| index + 1);
                let reference = baseline.map_or(rank, |previous| previous[ranks.len()]);
                let delta = reference
                    .zip(rank)
                    .map(|(base, current)| base as isize - current as isize);
                let change = match (reference, rank) {
                    (None, Some(_)) => "gained",
                    (Some(_), None) => "lost",
                    (None, None) => "both_missed",
                    (Some(_), Some(_)) => "ranked",
                };
                println!(
                    "{}",
                    json!({
                        "type": "rank", "arm": arm.name, "mode": mode, "limit": limit,
                        "class": query.suite, "query": query.text, "relevant": query.relevant,
                        "rank": rank, "baseline_rank": reference, "delta": delta, "change": change,
                        "relevant_distance": rank.map(|rank| hits[rank - 1].distance),
                        "ordered_ids": hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                    })
                );
                ranks.push(rank);
                if limit == 10 {
                    classes.entry(query.suite).or_default().push(rank);
                }
            }
            for (class, ranks) in classes {
                let count = ranks.len() as f64;
                let found = ranks.iter().flatten().count();
                let top3 = ranks.iter().flatten().filter(|&&rank| rank <= 3).count();
                let rr: f64 = ranks.iter().flatten().map(|&rank| 1.0 / rank as f64).sum();
                println!(
                    "{}",
                    json!({
                        "type": "class", "arm": arm.name, "mode": mode, "limit": limit, "class": class,
                        "queries": ranks.len(), "recall_at_10": found as f64 / count,
                        "top3_hit": top3 as f64 / count, "mrr_at_10": rr / count,
                    })
                );
            }
        }
    }
    ranks
}

fn report_punctuation_fallback(arm: &Arm, model: &str) {
    let (mut rows, collision) = punctuation_fixture();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut client = arm.start(db_dir.path(), model);
    let target = *client.store_items(&rows).last().unwrap() as usize;
    let args = json!({"query": "quartz?", "limit": 10, "tags": [TAG]});
    for with_collision in [false, true] {
        if with_collision {
            client.store_items(std::slice::from_ref(&collision));
            rows.push(collision.clone());
        }
        let hits = search(&mut client, &args, &rows);
        let rank = hits
            .iter()
            .position(|hit| hit.id == target)
            .map(|index| index + 1);
        println!(
            "{}",
            json!({
                "type": "rank_pair", "arm": arm.name, "case": "punctuation_fallback",
                "query": "quartz?", "limit": 10, "with_untagged_collision": with_collision, "rank": rank,
            })
        );
    }
    client.close();
}

fn report_cost(client: &mut McpClient, arm: &Arm, rows: &[Value], samples: usize) {
    let long = long_context_memory("");
    for (case, query) in [
        ("no_match", "Where is the nebular spectrograph aligned?"),
        ("common_match", "Routine telemetry review"),
        ("short", "::"),
        ("long_paste", long.trim_end()),
        ("filtered", CUTOFF_QUERY),
    ] {
        let mut args = json!({"query": query, "limit": 10});
        if case == "filtered" {
            args["tags"] = json!([TAG, "scope"]);
        }
        search(client, &args, rows);
        let mut ms = Vec::with_capacity(samples);
        for _ in 0..samples {
            let start = Instant::now();
            client.call_tool("memory_search", args.clone());
            ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        ms.sort_by(f64::total_cmp);
        println!(
            "{}",
            json!({
                "type": "cost", "arm": arm.name, "rows": rows.len(), "case": case, "samples": samples,
                "median_ms": ms[(samples - 1) / 2].midpoint(ms[samples / 2]),
                "p95_ms": ms[(samples * 95).div_ceil(100) - 1],
            })
        );
    }
}

fn main() {
    let count = env::var("MEMLITE_REPLAY_ROWS").map_or(ROWS, |value| value.parse().unwrap());
    assert!(
        [ROWS, 1_000, 10_000].contains(&count),
        "MEMLITE_REPLAY_ROWS must be {ROWS}, 1000 or 10000"
    );
    let rows = fixture(count);
    let queries = labeled_queries();
    let names: HashSet<_> = rows
        .iter()
        .map(|row| {
            assert_eq!(row["tags"][0], TAG);
            row["summary"].as_str().unwrap()
        })
        .collect();
    assert_eq!(names.len(), count);
    assert_eq!(queries.len(), 31);
    assert!(queries.iter().all(|query| names.contains(query.relevant)));
    let Ok(arms) = env::var("MEMLITE_REPLAY_ARMS") else {
        println!(
            "fixture checked: {count} rows, {} queries; set MEMLITE_REPLAY_ARMS to run (see benches/search_replay.md)",
            queries.len()
        );
        return;
    };
    let arms: Vec<Arm> =
        serde_json::from_str(&arms).expect("MEMLITE_REPLAY_ARMS must be a JSON array");
    assert!(!arms.is_empty(), "at least one arm required");
    assert!(arms.iter().all(|arm| !arm.name.is_empty()));
    assert_eq!(
        arms.iter()
            .map(|arm| &arm.name)
            .collect::<HashSet<_>>()
            .len(),
        arms.len(),
        "arm names must be unique"
    );
    let model = env::var("MEMLITE_EMBEDDING_MODEL").unwrap_or_else(|_| MODEL.to_owned());
    let seed = tempfile::tempdir_in("/tmp").unwrap();
    prepare_snapshot(
        seed.path(),
        env::var_os("MEMLITE_REPLAY_SNAPSHOT").map(PathBuf::from),
        &arms[0],
        &model,
        &rows,
    );
    println!(
        "{}",
        json!({"type": "run", "fixture": MANIFEST, "rows": count, "model": model, "baseline": arms[0].name})
    );

    let mut baseline = None;
    let mut baseline_max = None;
    let mut distances = HashMap::new();
    for arm in &arms {
        let copy = tempfile::tempdir_in("/tmp").unwrap();
        copy_snapshot(seed.path(), copy.path());
        let mut client = arm.start(copy.path(), &model);
        if count == ROWS {
            let max = check_filters(&mut client, arm, &rows, baseline_max);
            baseline_max.get_or_insert(max);
            let ranks = report_quality(
                &mut client,
                arm,
                &rows,
                &queries,
                baseline.as_deref(),
                &mut distances,
            );
            baseline.get_or_insert(ranks);
        } else {
            let samples =
                env::var("MEMLITE_REPLAY_COST_SAMPLES").map_or(25, |value| value.parse().unwrap());
            assert!(samples > 0);
            report_cost(&mut client, arm, &rows, samples);
        }
        client.close();
        if count == ROWS {
            report_punctuation_fallback(arm, &model);
        }
    }
}
