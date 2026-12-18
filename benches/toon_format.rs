//! Compares result sizes and encoding times for representative MCP payloads.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use serde_json::{Value, json};

#[allow(dead_code, unused_imports)]
#[path = "../src/config.rs"]
mod config;
#[allow(dead_code, unused_imports)]
#[path = "../src/db/mod.rs"]
mod db;
#[allow(dead_code)]
#[path = "../src/output.rs"]
mod output;

#[path = "support/memory_formats.rs"]
mod memory_formats;

fn hubs_payload() -> Value {
    Value::Array(
        (0..20)
            .map(|i| {
                json!({
                    "id": i + 1,
                    "summary": format!("Architecture hub {i}"),
                    "memory_type": "project",
                    "out_degree": 8 + i,
                    "in_degree": 5 + i
                })
            })
            .collect(),
    )
}

fn graph_summary(i: usize) -> String {
    format!("Graph memory node {i}: compact selection row for deferred retrieval")
}

fn neighbors_payload() -> Value {
    let rows = |start: usize| -> Vec<Value> {
        (start..start + 10)
            .map(|i| {
                json!({
                    "id": i + 1,
                    "kind": "related_to",
                    "memory_type": "project",
                    "summary": graph_summary(i),
                })
            })
            .collect()
    };
    json!({
        "outgoing": rows(0), "incoming": rows(10),
        "outgoing_truncated": false, "incoming_truncated": false,
    })
}

fn traverse_payload() -> Value {
    let nodes: Vec<_> = (0..20)
        .map(|i| {
            json!({
                "id": i + 1,
                "depth": i % 4,
                "via_kind": if i == 0 { "" } else { "related_to" },
                "memory_type": "project",
                "summary": graph_summary(i),
            })
        })
        .collect();
    let edges: Vec<_> = (1..20)
        .map(|i| json!({"from_id": i, "to_id": i + 1, "kind": "related_to"}))
        .collect();
    json!({"start_id": 1, "nodes": nodes, "edges": edges, "truncated": false})
}

fn path_payload() -> Value {
    let path: Vec<_> = (0..10)
        .map(|i| {
            json!({
                "id": i + 1,
                "via_kind": if i == 0 { "" } else { "related_to" },
                "memory_type": "project",
                "summary": graph_summary(i),
            })
        })
        .collect();
    json!({"found": true, "path": path})
}

fn payloads() -> Vec<(&'static str, Value)> {
    vec![
        ("store_100", json!({"ids": (1..=100).collect::<Vec<_>>()})),
        ("hubs_20_uniform", hubs_payload()),
        ("neighbors_20_uniform", neighbors_payload()),
        ("traverse_20_uniform", traverse_payload()),
        ("path_10_uniform", path_payload()),
        (
            "tags_20",
            json!({
                "memlite-mcp": 46,
                "architecture": 20,
                "schema": 9,
                "feature": 11,
                "performance": 3,
                "testing": 1,
                "benchmark": 1,
                "mcp": 3,
                "db": 12,
                "graph": 2,
                "embeddings": 4,
                "config": 5,
                "refactor": 6,
                "documentation": 1,
                "rust": 1,
                "tools": 3,
                "relations": 1,
                "search": 4,
                "integration": 1,
                "optimization": 1
            }),
        ),
    ]
}

fn bench_formats(c: &mut Criterion) {
    for (name, payload) in payloads() {
        let json = serde_json::to_string(&payload).unwrap();
        let toon = serde_toon::to_string(&payload).unwrap();
        let decoded: Value = serde_toon::from_str(&toon).unwrap();
        assert_eq!(decoded, payload);

        println!(
            "format_size case={name} json_bytes={} toon_bytes={} toon_ratio={:.3} json_chars={} toon_chars={}",
            json.len(),
            toon.len(),
            toon.len() as f64 / json.len() as f64,
            json.chars().count(),
            toon.chars().count()
        );

        let mut group = c.benchmark_group(format!("format_encode/{name}"));
        group.bench_function("json", |b| {
            b.iter(|| serde_json::to_string(black_box(&payload)).unwrap())
        });
        group.bench_function("toon", |b| {
            b.iter(|| serde_toon::to_string(black_box(&payload)).unwrap())
        });
        group.finish();
    }
}

criterion_group!(benches, bench_formats, memory_formats::bench_memory_formats);
criterion_main!(benches);
