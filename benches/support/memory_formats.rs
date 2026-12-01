use std::{hint::black_box, time::SystemTime};

use criterion::Criterion;
use serde_json::{Value, json};
use tiktoken_rs::{cl100k_base_singleton, o200k_base_singleton};

use crate::{
    db::types::{CompactMemory, Memory, MemoryAttrSeverity, MemoryAttrs, MemoryStatus, MemoryType},
    output::{
        compact_list_json, format_unix_timestamp, list_json, render_compact_list_results,
        render_list_results, render_search_results, render_toon, round_to, search_json,
    },
};

const PROSE: &[(&str, &str)] = &[
    (
        "Cursor pagination preserves order across requests",
        "Order rows by timestamp and stable identifier. When two updates share a timestamp, compare both cursor fields before fetching the next page.",
    ),
    (
        "Checksums and retries protect cache writes",
        "Download to a temporary file first. Validate the checksum before renaming it into place.\n\nRetry only the transfer; a mismatched checksum is an error, not a transient timeout.",
    ),
    (
        "Vector migrations need a rollback and a cold-start check",
        r#"## Migration checklist

1. Snapshot the database before writing new vectors.
2. Run a smoke test with a fresh connection and verify that the counts match the snapshot.
3. Keep the old index until all readers have switched.

```rust
let path = "cache\\vectors";
assert_eq!(store.count().await?, expected);
```

Record timings with the model already loaded. The startup measurement belongs in a separate case so it does not hide small query regressions.
"#,
    ),
    (
        "Unicode labels like café, 日本語, and 🦀 survive export",
        "Keep label text verbatim.\n\tExamples: \"café\", 日本語, 🦀.\nA comma inside a label is data, not a separator.",
    ),
];

fn sample_memory(i: usize, mixed: bool, today: i64) -> Memory {
    let (summary, content) = PROSE[i % PROSE.len()];
    let finding = !mixed || i.is_multiple_of(2);
    Memory {
        id: 1001 + i as i64,
        content: content.to_owned(),
        summary: summary.to_owned(),
        tags: if mixed && !i.is_multiple_of(3) {
            vec!["storage".to_owned(), "edge cases, \"quoted\"".to_owned()]
        } else {
            vec![]
        },
        created_at: today - 5 * 86_400,
        updated_at: today - 86_400,
        context: (mixed && i % 3 == 1).then(|| {
            "Background: rerun after upgrading the worker.\nUse a clean database for the baseline."
                .to_owned()
        }),
        confidence: 0.975,
        decay_rate: if mixed && i.is_multiple_of(5) {
            0.012
        } else {
            0.0
        },
        last_seen_at: if i.is_multiple_of(2) {
            0
        } else {
            today - 86_400
        },
        memory_type: if finding {
            Some(MemoryType::Finding)
        } else if i.is_multiple_of(3) {
            None
        } else {
            Some(MemoryType::Project)
        },
        attrs: if finding {
            MemoryAttrs {
                status: Some(MemoryStatus::Open),
                severity: Some(MemoryAttrSeverity::Low),
                ..MemoryAttrs::default()
            }
        } else {
            MemoryAttrs::default()
        },
        relations: if mixed && i.is_multiple_of(4) {
            [("49".to_owned(), "related_to".to_owned())].into()
        } else {
            Default::default()
        },
        refs: if mixed && i.is_multiple_of(3) {
            vec!["src/db/store.rs:123".to_owned()]
        } else {
            vec![]
        },
    }
}

fn compact_memory(memory: Memory) -> CompactMemory {
    CompactMemory {
        id: memory.id,
        summary: memory.summary,
        tags: memory.tags,
        created_at: memory.created_at,
        updated_at: memory.updated_at,
        confidence: memory.confidence,
        decay_rate: memory.decay_rate,
        last_seen_at: memory.last_seen_at,
        memory_type: memory.memory_type,
        attrs: memory.attrs,
        relations: memory.relations,
        refs: memory.refs,
    }
}

fn project(mut value: Value) -> Value {
    for row in value.as_array_mut().unwrap() {
        let fields = row.as_object_mut().unwrap();
        let is_search = fields.contains_key("distance");
        let confidence = fields.shift_remove("confidence").unwrap();
        let rate = fields.shift_remove("decay_rate").unwrap();
        let seen = fields
            .shift_remove("last_seen_at")
            .unwrap()
            .as_i64()
            .unwrap();
        let created = fields["created_at"].as_i64().unwrap();
        for key in ["created_at", "updated_at"] {
            fields[key] = format_unix_timestamp(fields[key].as_i64().unwrap()).into();
        }
        if !is_search && rate.as_f64().unwrap() > 0.0 {
            fields.insert(
                "decay".to_owned(),
                json!({
                    "confidence": confidence,
                    "rate": rate,
                    "last_seen_at": format_unix_timestamp(if seen > 0 { seen } else { created }),
                }),
            );
        }
        if fields["memory_type"].is_null() {
            fields["memory_type"] = "untyped".into();
        }
        for (key, digits) in [("distance", 4), ("effective_confidence", 3)] {
            if let Some(score) = fields.get_mut(key) {
                *score = round_to(score.as_f64().unwrap(), digits).into();
            }
        }
        fields.retain(|key, value| {
            !value.is_null()
                && !value.as_array().is_some_and(Vec::is_empty)
                && !value.as_object().is_some_and(serde_json::Map::is_empty)
                && !(key == "context" && value == "")
        });
    }
    value
}

fn report_size(case: &str, format: &str, text: &str) {
    println!(
        "memory_format case={case} format={format} bytes={} o200k={} cl100k={}",
        text.len(),
        o200k_base_singleton().encode_ordinary(text).len(),
        cl100k_base_singleton().encode_ordinary(text).len(),
    );
}

fn bench_case(
    c: &mut Criterion,
    name: &str,
    block: impl Fn() -> String,
    cli_projection: impl Fn() -> Value,
) {
    let payload = project(cli_projection());
    let toon = render_toon(payload.clone()).unwrap();
    assert_eq!(serde_toon::from_str::<Value>(&toon).unwrap(), payload);

    let direct = render_toon(cli_projection()).unwrap();
    println!(
        "memory_toon_shape case={name} header={}",
        toon.lines().next().unwrap()
    );
    report_size(name, "block", &block());
    report_size(name, "toon_projected", &toon);
    report_size(name, "toon_cli", &direct);
    report_size(
        name,
        "json_projected",
        &serde_json::to_string(&payload).unwrap(),
    );

    // Timing from memory rows, including candidate projection and compaction
    let mut group = c.benchmark_group(format!("memory_encode/{name}"));
    group.bench_function("block", |b| b.iter(&block));
    group.bench_function("toon_projected", |b| {
        b.iter(|| render_toon(project(cli_projection())).unwrap())
    });
    group.bench_function("toon_cli", |b| {
        b.iter(|| render_toon(cli_projection()).unwrap())
    });
    group.finish();
}

pub(super) fn bench_memory_formats(c: &mut Criterion) {
    let today = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86_400
        * 86_400;
    for (profile, mixed) in [("mixed", true), ("uniform_nested", false)] {
        let list: Vec<_> = (0..20).map(|i| sample_memory(i, mixed, today)).collect();
        let compact: Vec<_> = (0..20)
            .map(|i| compact_memory(sample_memory(i, mixed, today)))
            .collect();
        let search: Vec<_> = (0..10)
            .map(|i| (sample_memory(i, mixed, today), 0.12345 + i as f64 / 100.0))
            .collect();
        for (mode, full) in [("compact", false), ("full", true)] {
            bench_case(
                c,
                &format!("{profile}/search_{mode}_10"),
                || render_search_results(black_box(&search), full),
                || search_json(black_box(&search), full),
            );
        }
        bench_case(
            c,
            &format!("{profile}/list_compact_20"),
            || render_compact_list_results(black_box(&compact)),
            || compact_list_json(black_box(&compact)),
        );
        bench_case(
            c,
            &format!("{profile}/list_full_20"),
            || render_list_results(black_box(&list), true),
            || list_json(black_box(&list), true),
        );
        if mixed {
            bench_case(
                c,
                "mixed/list_full_1",
                || render_list_results(black_box(&list[2..3]), true),
                || list_json(black_box(&list[2..3]), true),
            );
        }
    }
}
