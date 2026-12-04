pub(super) const SUITES: [&str; 3] = [
    "english_semantic_paraphrases",
    "multilingual_cross_lingual",
    "long_context",
];
pub(super) struct CorpusItem {
    pub(super) name: &'static str,
    pub(super) text: String,
}

pub(super) struct LabeledQuery {
    pub(super) suite: &'static str,
    pub(super) text: &'static str,
    pub(super) relevant: &'static str,
}
pub(super) fn long_context_memory(detail: &str) -> String {
    let mut text = "Routine archival context with no incident specific details. ".repeat(120);
    text.push_str(detail);
    text
}

pub(super) fn corpus() -> Vec<CorpusItem> {
    vec![
        CorpusItem {
            name: "audit-events",
            text: "Decision: account changes are written as immutable events. Current state is rebuilt from the event stream so every prior value remains inspectable.".into(),
        },
        CorpusItem {
            name: "refresh-lock",
            text: "Fix: token renewal now uses one process wide mutex. Concurrent requests wait for the first refresh instead of invalidating each other's credentials.".into(),
        },
        CorpusItem {
            name: "retry-cap",
            text: "Worker retries use exponential backoff with jitter. The delay stops growing at thirty seconds before the next delivery attempt.".into(),
        },
        CorpusItem {
            name: "wal-backup",
            text: "Run a WAL checkpoint before copying the SQLite database. Copying only the main file while writes remain in the log can produce an incomplete backup.".into(),
        },
        CorpusItem {
            name: "secrets-es",
            text: "Seguridad: los secretos de la API se rotan cada noventa días. La credencial anterior sigue válida durante una hora para permitir el despliegue gradual.".into(),
        },
        CorpusItem {
            name: "offline-fr",
            text: "Synchronisation mobile: en cas de modification hors ligne concurrente, le serveur conserve la version ayant l'horodatage le plus récent et archive l'autre.".into(),
        },
        CorpusItem {
            name: "thumbnails-ja",
            text: "画像アップロード時に三つのサムネイルを生成する。元画像は非同期処理の完了後も監査用に保存する。".into(),
        },
        CorpusItem {
            name: "rollback-en",
            text: "Deployment rollback is automatic when the checkout error rate exceeds five percent for three consecutive minutes.".into(),
        },
        CorpusItem {
            name: "billing-tail",
            text: long_context_memory("Late incident detail: invoice reconciliation failed because the tax rounding mode differed between the ledger and payment processor."),
        },
        CorpusItem {
            name: "scheduler-tail",
            text: long_context_memory("Late incident detail: the overnight scheduler skipped jobs after a daylight saving clock change created a nonexistent local time."),
        },
        CorpusItem {
            name: "encryption-tail",
            text: long_context_memory("Late policy detail: archived customer exports must use envelope encryption with a separate data key for every tenant."),
        },
        CorpusItem {
            name: "theme",
            text: "The web client stores light and dark theme preference in local storage and follows the operating system when no preference exists.".into(),
        },
        CorpusItem {
            name: "connection-pool",
            text: "The PostgreSQL pool permits twenty active connections and rejects acquisition after a two second timeout.".into(),
        },
        CorpusItem {
            name: "email-digest",
            text: "Weekly email digests are assembled every Monday and omit projects that had no activity during the previous seven days.".into(),
        },
        CorpusItem {
            name: "metrics-retention",
            text: "High resolution service metrics remain available for fourteen days before aggregation into hourly samples.".into(),
        },
        CorpusItem {
            name: "crash-symbols",
            text: "Mobile release builds upload debug symbols so crash reports can be symbolicated without shipping symbols in the application bundle.".into(),
        },
    ]
}

pub(super) fn queries() -> Vec<LabeledQuery> {
    vec![
        LabeledQuery {
            suite: SUITES[0],
            text: "How can we inspect every older value after an account record changes?",
            relevant: "audit-events",
        },
        LabeledQuery {
            suite: SUITES[0],
            text: "What prevents simultaneous credential renewals from interfering with one another?",
            relevant: "refresh-lock",
        },
        LabeledQuery {
            suite: SUITES[0],
            text: "What is the longest pause between failed job delivery attempts?",
            relevant: "retry-cap",
        },
        LabeledQuery {
            suite: SUITES[0],
            text: "Which preparation makes a live SQLite copy complete?",
            relevant: "wal-backup",
        },
        LabeledQuery {
            suite: SUITES[1],
            text: "How often are API credentials replaced, and how long does the old one overlap?",
            relevant: "secrets-es",
        },
        LabeledQuery {
            suite: SUITES[1],
            text: "How does mobile sync resolve two offline edits to the same record?",
            relevant: "offline-fr",
        },
        LabeledQuery {
            suite: SUITES[1],
            text: "What derivative images are produced when a user uploads a picture?",
            relevant: "thumbnails-ja",
        },
        LabeledQuery {
            suite: SUITES[1],
            text: "¿Cuándo revierte automáticamente una publicación defectuosa?",
            relevant: "rollback-en",
        },
        LabeledQuery {
            suite: SUITES[2],
            text: "Why did ledger invoices disagree with processor totals?",
            relevant: "billing-tail",
        },
        LabeledQuery {
            suite: SUITES[2],
            text: "Why were overnight jobs missed when the clocks changed?",
            relevant: "scheduler-tail",
        },
        LabeledQuery {
            suite: SUITES[2],
            text: "How must old customer export files be encrypted per tenant?",
            relevant: "encryption-tail",
        },
    ]
}
