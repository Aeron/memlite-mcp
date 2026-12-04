//! End-to-end benchmarks for the memlite MCP tools.
//!
//! Spawns the server binary as a child process and drives it via JSON-RPC
//! over stdio, measuring round-trip latency per tool call at steady state.
//!
//! Each benchmark case creates its own server process so corpus state
//! does not bleed between cases.
//!
//! Run: `cargo bench`

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "support/mcp_client.rs"]
mod mcp_client;

use mcp_client::McpClient;

// Content used for write/warm iterations.
const BENCH_CONTENT: &str = "notes on Rust async runtime design: tokio executor, task scheduling, and backpressure handling";

// Query used for search/n100 iterations.
const BENCH_QUERY: &str = "async runtime and task scheduling";

// Varied strings cycled when seeding a corpus for read benchmarks.
const SEED_CONTENT: &[&str] = &[
    "Rust ownership model and borrow checker semantics for safe concurrency",
    "database indexing strategies for high-write workloads using B-trees",
    "REST API design with versioning, pagination, and backward compatibility",
    "container orchestration: Kubernetes pod lifecycle and health probes",
    "distributed tracing with OpenTelemetry spans and context propagation",
    "authentication flows: OAuth2 PKCE, JWT validation, and token rotation",
    "compiler frontend: lexer, recursive-descent parser, and typed AST",
    "ML inference pipeline: feature normalization and model serving latency",
];

impl McpClient {
    fn new(db_dir: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_memlite"));
        command.stderr(Stdio::null());
        Self::spawn(command, "/bench", db_dir)
    }

    fn store(&mut self, content: &str, tags: &[&str]) -> i64 {
        self.store_items(&[json!({
            "content": content,
            "summary": "Benchmark memory",
            "tags": tags,
            "memory_type": "reference"
        })])[0]
    }

    fn search(&mut self, query: &str, limit: u32) {
        self.call_tool("memory_search", json!({"query": query, "limit": limit}));
    }

    fn list(&mut self, limit: u32, include_content: bool) {
        self.call_tool(
            "memory_list",
            json!({"limit": limit, "include_content": include_content}),
        );
    }

    fn tags(&mut self) {
        self.call_tool("memory_tags", json!({}));
    }
}

/// Seeds `count` memories via `memory_store` (100 items per call), cycling through `SEED_CONTENT`.
///
/// Batching keeps seeding time manageable for large corpora: ONNX runs one
/// inference pass per batch instead of per item. Also warms the ONNX runtime
/// as a side effect; subsequent calls reflect steady-state latency.
///
/// Approximate seeding times (bge-small, M-series Mac): 100 ~1s, 1k ~5s,
/// 10k ~30s, 100k ~5min.
fn seed(client: &mut McpClient, count: usize) {
    const BATCH: usize = 100;
    let mut i = 0;
    while i < count {
        let n = (count - i).min(BATCH);
        let items: Vec<Value> = (0..n)
            .map(|j| {
                json!({
                    "content": SEED_CONTENT[(i + j) % SEED_CONTENT.len()],
                    "summary": format!("Seeded benchmark memory {}", i + j),
                    "tags": ["seeded"],
                    "memory_type": "reference"
                })
            })
            .collect();
        client.call_tool("memory_store", json!({"items": items}));
        i += n;
    }
}

fn seeded_client(count: usize) -> (McpClient, TempDir) {
    let tmp = TempDir::new_in("/tmp").unwrap();
    let mut client = McpClient::new(tmp.path());
    seed(&mut client, count);
    (client, tmp)
}

fn bench_write(c: &mut Criterion) {
    let mut group = c.benchmark_group("write");
    group.measurement_time(Duration::from_secs(20));
    group.sample_size(30);
    let mut state = None;
    group.bench_function("warm", |b| {
        // Initializing one process lazily for this matched benchmark
        let (client, _) = state.get_or_insert_with(|| {
            let tmp = TempDir::new_in("/tmp").unwrap();
            let mut client = McpClient::new(tmp.path());
            client.store("warmup", &[]);
            (client, tmp)
        });
        b.iter(|| client.store(BENCH_CONTENT, &["bench"]));
    });
    group.finish();
}

fn bench_search(c: &mut Criterion) {
    let mut group = c.benchmark_group("search");
    group.measurement_time(Duration::from_secs(30));
    group.sample_size(20);

    // Seeding each matched corpus once before its timed samples
    for &n in &[100usize, 1_000, 10_000, 100_000] {
        let mut state = None;
        group.bench_with_input(BenchmarkId::new("n", n), &n, |b, &n| {
            let (client, _) = state.get_or_insert_with(|| seeded_client(n));
            b.iter(|| client.search(BENCH_QUERY, 10));
        });
    }

    group.finish();
}

fn bench_list(c: &mut Criterion) {
    let mut group = c.benchmark_group("list/n100");
    for (name, include_content) in [("full", true), ("compact", false)] {
        let mut state = None;
        group.bench_function(name, |b| {
            let (client, _) = state.get_or_insert_with(|| seeded_client(100));
            b.iter(|| client.list(20, include_content));
        });
    }
    group.finish();
}

fn bench_tags(c: &mut Criterion) {
    let mut group = c.benchmark_group("tags");
    let mut state = None;
    group.bench_function("n100", |b| {
        let (client, _) = state.get_or_insert_with(|| seeded_client(100));
        b.iter(|| client.tags());
    });
    group.finish();
}

criterion_group!(benches, bench_write, bench_search, bench_list, bench_tags);
criterion_main!(benches);
