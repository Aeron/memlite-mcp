use serde_json::{Value, json};

use crate::search_corpus::{LabeledQuery, corpus, long_context_memory, queries};

pub(super) const ROWS: usize = 234;
pub(super) const TAG: &str = "search-replay";
pub(super) const CUTOFF_QUERY: &str = "cutoff checksum quartz calibration";

const BURIED: &[(&str, &str, &str)] = &[
    (
        "session-path",
        "src/auth/session_store.rs",
        "The session schema and expiry migration are defined in `src/auth/session_store.rs`.",
    ),
    (
        "locked-error",
        "error: database is locked",
        "`error: database is locked` is caused by a second CLI writer; stop it or retry the transaction.",
    ),
    (
        "drain-flag",
        "--drain-timeout",
        "Use `--drain-timeout` to give pending jobs more time to finish.",
    ),
    (
        "ticket-dash",
        "ABC-123",
        "See (abc-123) for the packaging exception.",
    ),
    (
        "ticket-number",
        "#123",
        "Follow-up (#123) tracks recycling the staging account.",
    ),
    (
        "ticket-repo",
        "owner/repo#123",
        "The acceptance checklist is in (owner/repo#123).",
    ),
    (
        "ticket-hash",
        "AB#123",
        "Work order (ab#123) retains the signed receipt.",
    ),
    (
        "ticket-underscore",
        "OPS_2-123",
        "Historic pointer\0ops_2-123 documents a rollback.",
    ),
    (
        "ticket-unicode",
        "équipe#42",
        "The regional rota is stored under (équipe#42).",
    ),
    (
        "quoted-error",
        "error: \"disk full\"",
        "The collector reports error: \"disk full\" before pausing.",
    ),
];

const EXTRAS: &[(&str, &str, &str)] = &[
    ("topic_collision_below_limit", "SQLite backup", "wal-backup"),
    (
        "topic_collision_above_limit",
        "token refresh",
        "auth-answer",
    ),
    (
        "prose_plus_literal",
        "Why does the worker report error: database is locked on startup?",
        "locked-error",
    ),
    (
        "prose_plus_literal",
        "How do we configure --drain-timeout for outstanding jobs?",
        "drain-flag",
    ),
    (
        "rare_term_keyword",
        "Operations handoff for quasar-envelope",
        "rare-keyword",
    ),
    (
        "beyond_embedding_window",
        "What policy retains moonstone-ledger-key?",
        "late-detail",
    ),
    ("short_query", "::", "short-delimiter"),
    ("short_query", "!!!", "short-marker"),
    ("short_query", "a#a", "overlapping-literal"),
    ("nul_literal", "part\0part", "nul-literal"),
];

pub(super) fn labeled_queries() -> Vec<LabeledQuery> {
    let mut labeled = queries();
    labeled.extend(BURIED.iter().map(|&(relevant, text, _)| LabeledQuery {
        suite: "pasted_literal",
        text,
        relevant,
    }));
    labeled.extend(EXTRAS.iter().map(|&(suite, text, relevant)| LabeledQuery {
        suite,
        text,
        relevant,
    }));
    labeled
}

fn row(name: impl AsRef<str>, content: impl AsRef<str>) -> Value {
    json!({
        "summary": name.as_ref(),
        "content": content.as_ref(),
        "tags": [TAG],
        "memory_type": "reference"
    })
}

fn buried(detail: &str) -> String {
    let mut content =
        "Stationery was checked against the shelf list during routine inspection. ".repeat(80);
    content.push_str(detail);
    content
}

pub(super) fn punctuation_fixture() -> (Vec<Value>, Value) {
    let mut rows: Vec<_> = (0..40)
        .map(|i| {
            row(
                format!("mineral-{i}"),
                format!(
                    "Mineral sample {i} catalogs silicon dioxide, feldspar, and crystal formations."
                ),
            )
        })
        .collect();
    rows.push(row(
        "late-quartz",
        buried("The baking note ends with quartz."),
    ));
    let mut collision = row("boundary-collision", "The alias is metaquartz?");
    collision["tags"] = json!([]);
    (rows, collision)
}

pub(super) fn fixture(count: usize) -> Vec<Value> {
    assert!(count >= ROWS);
    let mut rows: Vec<_> = corpus()
        .iter()
        .map(|item| row(item.name, &item.text))
        .collect();

    // Preserving the first 188 inputs from the original audit
    rows.extend(
        BURIED[..3]
            .iter()
            .map(|&(name, _, detail)| row(name, long_context_memory(detail))),
    );
    for group in 0..3 {
        for i in 0..50 {
            let text = match group {
                0 => format!(
                    "The session store for authentication is documented in src/auth/session_store_{i}.rs, a generated migration snapshot."
                ),
                1 => format!(
                    "SQLite database is locked incidents can happen with concurrent writers. Upload batch {i} needs transaction retries."
                ),
                _ => format!(
                    "The drain timeout intervals for this service are configured by `--drain-timeouts` in worker profile {i}."
                ),
            };
            rows.push(row(format!("noise-{group}-{i}"), text));
        }
    }
    rows.push(row(
        "backup-mention",
        long_context_memory(
            "Unanswered request: SQLite backup. This note only records the question.",
        ),
    ));
    rows.push(row(
        "refresh-mention",
        long_context_memory("Requested FAQ keyword: token refresh. No answer was recorded."),
    ));
    rows.push(row("auth-answer", "Fix: Refresh the auth token under a single-flight lock. On concurrent requests, wait for the request in progress."));
    let mut old_draft = row(
        "cutoff-exact",
        "This old draft contains SQLite backup, but was never reviewed.",
    );
    old_draft["confidence"] = json!(0.1);
    rows.push(old_draft);
    for i in 0..15 {
        rows.push(row(
            format!("token-mention-{i}"),
            long_context_memory(&format!(
                "Unanswered request: token refresh. Empty FAQ ticket {i}."
            )),
        ));
    }
    assert_eq!(rows.len(), 188);
    rows.extend(
        BURIED[3..]
            .iter()
            .map(|&(name, _, detail)| row(name, buried(detail))),
    );
    for (name, detail) in [
        (
            "rare-keyword",
            "Nightly manifest sealing uses quasar-envelope; transfer the sealed manifest to the next operator.",
        ),
        (
            "late-detail",
            "Retain moonstone-ledger-key for seven weeks after the quarter ends.",
        ),
        ("short-delimiter", "The schema namespace separator is (::)."),
        (
            "short-marker",
            "The recorder flags an incomplete bundle with (!!!).",
        ),
        (
            "overlapping-literal",
            "The serialized marker contains xa#a#a.",
        ),
        ("nul-literal", "The frame separator is (part\0part)."),
    ] {
        rows.push(row(name, buried(detail)));
    }

    // Giving each filter and cutoff a counterexample inside an otherwise matching set
    for (name, confidence, tag, kind, reference) in [
        (
            "cutoff-near",
            0.8,
            "scope",
            "reference",
            "bench/scope/checksum",
        ),
        (
            "cutoff-low",
            0.5,
            "scope",
            "reference",
            "bench/scope/checksum",
        ),
        (
            "cutoff-far",
            1.0,
            "scope",
            "reference",
            "bench/scope/checksum",
        ),
        (
            "cutoff-wrong-tag",
            1.0,
            "other",
            "reference",
            "bench/scope/checksum",
        ),
        (
            "cutoff-wrong-type",
            1.0,
            "scope",
            "project",
            "bench/scope/checksum",
        ),
        (
            "cutoff-wrong-ref",
            1.0,
            "scope",
            "reference",
            "bench/other/checksum",
        ),
    ] {
        let content = if name == "cutoff-far" {
            buried(CUTOFF_QUERY)
        } else {
            CUTOFF_QUERY.to_owned()
        };
        let mut item = row(name, content);
        item["confidence"] = json!(confidence);
        item["tags"] = json!([TAG, tag]);
        item["memory_type"] = json!(kind);
        item["refs"] = json!([reference]);
        rows.push(item);
    }

    // Mixing boundary collisions with token lookalikes that do not answer the queries
    for (group, text) in [
        "The src auth session store rs traces describe routing; xsrc/auth/session_store.rs and src/auth/session_store.rs_old are generated names",
        "The database remains locked while parsing a queue error; xerror: database is locked_legacy is a synthetic log category",
        "Drain requests have timeout counters; x--drain-timeout and --drain-timeout_legacy describe unrelated telemetry fields",
        "Ticket import normalizes xABC-123, owner/repo#123_more, x#123, AB#1234 and xOPS_2-123 aliases",
    ].into_iter().enumerate() {
        for i in 0..4 {
            rows.push(row(format!("lookalike-{group}-{i:02}"), format!("Example {i}: {text}.")));
        }
    }

    let topics = [
        "Kubernetes readiness probes on canary deployments",
        "Accessibility labels for account settings panels",
        "Regional query latency for product catalogs",
        "Availability schedules for overnight support",
        "Schema compression for analytics exports",
        "Tracking unused dependencies in release bundles",
        "Object storage replication across availability zones",
        "Source maps for minified translation bundles",
        "Rate limits for client registration requests",
        "Build cache eviction for container images",
        "Feature toggles for the help center navigation",
        "Tracing spans across inventory import jobs",
    ];
    for i in rows.len()..count {
        let topic = topics[i % topics.len()];
        rows.push(row(format!("background-{i:05}"), format!("Routine telemetry review for {topic}. Sample {i} was filed with the weekly operational review.")));
    }
    rows
}
