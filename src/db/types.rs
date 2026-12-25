use serde::{Deserialize, Serialize};

use strum::{Display, EnumString};

use super::helpers::unix_secs;

/// Represents a single stored memory row.
#[derive(Debug, Serialize)]
pub struct Memory {
    /// Row identifier assigned by the database.
    pub id: i64,
    /// Full text of the memory; the field that is embedded for semantic search.
    pub content: String,
    /// One-sentence description for quick recall without reading the full content.
    pub summary: String,
    /// Category labels attached to this memory for grouping and filtering.
    pub tags: Vec<String>,
    /// Unix timestamp (seconds) when the row was first inserted.
    pub created_at: i64,
    /// Unix timestamp (seconds) when the row was last modified.
    pub updated_at: i64,
    /// Background rationale: why this memory matters, how decisions were reached, etc.
    pub context: Option<String>,
    /// Base confidence score in [0, 1]; 1.0 means fully trusted.
    pub confidence: f64,
    /// Per-day confidence decay rate; 0.0 means no decay.
    pub decay_rate: f64,
    /// Unix timestamp (seconds) when it was last seen (or confidence validated).
    /// 0 means the created_at timestamp is used as the baseline.
    pub last_seen_at: i64,
    /// Classification of stored content; None only for legacy rows.
    pub memory_type: Option<MemoryType>,
    /// Type-specific extra fields; serialized to the attrs JSON column.
    pub attrs: MemoryAttrs,
    /// Outgoing directed links keyed by stringified target identifier with a free-form kind label.
    pub relations: std::collections::BTreeMap<String, String>,
    /// External reference pointers: file paths, symbol names, URLs, issue IDs, etc.
    pub refs: Vec<String>,
}

fn calculate_effective_confidence(
    confidence: f64,
    decay_rate: f64,
    created_at: i64,
    last_seen_at: i64,
) -> f64 {
    if decay_rate <= 0.0 {
        return confidence.clamp(0.0, 1.0);
    }
    let seen_at = if last_seen_at > 0 {
        last_seen_at
    } else {
        created_at
    };
    let days = ((unix_secs() - seen_at).max(0) as f64) / 86400.0;
    (confidence - decay_rate * days).clamp(0.0, 1.0)
}

fn calculate_age_days(updated_at: i64) -> u64 {
    ((unix_secs() - updated_at).max(0) as u64) / 86400
}

fn calculate_freshness_warning(
    confidence: f64,
    decay_rate: f64,
    created_at: i64,
    last_seen_at: i64,
    age_days: u64,
) -> Option<String> {
    let effective =
        calculate_effective_confidence(confidence, decay_rate, created_at, last_seen_at);
    if decay_rate > 0.0 && effective < confidence.clamp(0.0, 1.0) {
        let seen_at = if last_seen_at > 0 {
            last_seen_at
        } else {
            created_at
        };
        let validation_days = ((unix_secs() - seen_at).max(0) as u64) / 86400;
        return Some(format!(
            "decayed:{:.0}%<-{:.0}%,{}d",
            effective * 100.0,
            confidence.clamp(0.0, 1.0) * 100.0,
            validation_days,
        ));
    }

    (age_days > 30).then(|| format!("stale:{age_days}d"))
}

impl Memory {
    /// Computes the current effective confidence after applying time-based decay.
    ///
    /// Returns `confidence` unchanged when `decay_rate` is zero or non-positive.
    /// Falls back to `created_at` as the validation baseline when `last_seen_at` is 0.
    /// Result is clamped to [0.0, 1.0].
    pub fn effective_confidence(&self) -> f64 {
        calculate_effective_confidence(
            self.confidence,
            self.decay_rate,
            self.created_at,
            self.last_seen_at,
        )
    }

    /// Returns the number of whole days since this memory was last modified.
    pub fn age_days(&self) -> u64 {
        calculate_age_days(self.updated_at)
    }

    /// Returns a compact signal when this memory may be unreliable.
    ///
    /// Reports decay when effective confidence has fallen below the initial value,
    /// or staleness when the memory has not been updated in more than 30 days.
    pub fn freshness_warning(&self) -> Option<String> {
        calculate_freshness_warning(
            self.confidence,
            self.decay_rate,
            self.created_at,
            self.last_seen_at,
            self.age_days(),
        )
    }
}

/// Read-only projection used when full prose fields are omitted.
#[derive(Debug, Serialize)]
pub struct CompactMemory {
    /// Row identifier assigned by the database.
    pub id: i64,
    /// One-sentence description for quick recall without reading the full content.
    pub summary: String,
    /// Category labels attached to this memory for grouping and filtering.
    pub tags: Vec<String>,
    /// Unix timestamp (seconds) when the row was first inserted.
    pub created_at: i64,
    /// Unix timestamp (seconds) when the row was last modified.
    pub updated_at: i64,
    /// Base confidence score in [0, 1]; 1.0 means fully trusted.
    pub confidence: f64,
    /// Per-day confidence decay rate; 0.0 means no decay.
    pub decay_rate: f64,
    /// Unix timestamp (seconds) when it was last seen (or confidence validated).
    pub last_seen_at: i64,
    /// Classification of stored content; None only for legacy rows.
    pub memory_type: Option<MemoryType>,
    /// Type-specific extra fields; serialized to the attrs JSON column.
    pub attrs: MemoryAttrs,
    /// Outgoing directed links keyed by stringified target identifier with a free-form kind label.
    pub relations: std::collections::BTreeMap<String, String>,
    /// External reference pointers: file paths, symbol names, URLs, issue identifiers, etc.
    pub refs: Vec<String>,
}

impl CompactMemory {
    /// Computes the current effective confidence after applying time-based decay.
    pub fn effective_confidence(&self) -> f64 {
        calculate_effective_confidence(
            self.confidence,
            self.decay_rate,
            self.created_at,
            self.last_seen_at,
        )
    }

    /// Returns a compact signal when this memory may be unreliable.
    pub fn freshness_warning(&self) -> Option<String> {
        calculate_freshness_warning(
            self.confidence,
            self.decay_rate,
            self.created_at,
            self.last_seen_at,
            calculate_age_days(self.updated_at),
        )
    }
}

/// Minimal identity fields used by graph selection outputs.
#[derive(Debug, Clone)]
pub struct MemorySummary {
    /// Row identifier assigned by the database.
    pub id: i64,
    /// One-sentence description for quick recall without reading the full content.
    pub summary: String,
    /// Classification of stored content; None only for legacy rows.
    pub memory_type: Option<MemoryType>,
}

/// Classifies stored content for targeted filtering.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
    Default,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[schemars(description = "Stored content category for filtering.")]
pub enum MemoryType {
    /// Personal preferences, identity, or working style. Shared repository rules belong to `project`.
    #[schemars(
        description = "Personal preferences, identity, working style. Shared repo rules: `project`."
    )]
    User,
    /// Codebase facts and shared rules, including the technology stack, architecture, and constraints.
    /// The rationale for a choice belongs to `decision`.
    #[schemars(
        description = "Codebase facts and shared rules: stack, architecture, constraints. Choice rationale: `decision`."
    )]
    #[default]
    Project,
    /// Reusable external or domain knowledge, such as documentation, API details, or research findings.
    /// Facts specific to the codebase belong to `project`.
    #[schemars(
        description = "Reusable domain knowledge: docs, API details, research synthesis. Codebase facts: `project`."
    )]
    Reference,
    /// Concrete work or follow-up, including kickoff, handoff, and unfinished research.
    #[schemars(
        description = "Concrete work or follow-up, including unfinished research. Kickoff and handoff: same `task`. Roadmap: `plan`."
    )]
    Task,
    /// An assessment or risk, such as a comparison, review, audit result, or suspected defect.
    /// Confirmed defects belong to `issue`.
    #[schemars(
        description = "Assessment or risk: comparisons, reviews, audits, suspected defects. Confirmed defect: `issue`."
    )]
    Finding,
    /// A confirmed defect, including its root cause and fix. Remediation actions belong to `task`.
    #[schemars(description = "Confirmed defect, root cause, fix. Remediation action: `task`.")]
    Issue,
    /// A recorded choice, including the options considered and the reasoning behind the choice.
    /// A recommendation alone belongs to `finding`.
    #[schemars(
        description = "Recorded choice, options considered, rationale. Recommendation alone: `finding`."
    )]
    Decision,
    /// A multi-step strategy or phased roadmap that links tasks and decisions. A single action belongs to `task`.
    #[schemars(
        description = "Multi-step strategy or phased roadmap linking tasks and decisions. Single action: `task`."
    )]
    Plan,
}

/// Tracks the lifecycle state of a memory, primarily for tasks, issues, and findings.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[schemars(description = "Memory lifecycle state. Mostly for tasks, issues, findings.")]
pub enum MemoryStatus {
    /// Active and still unresolved.
    #[schemars(description = "Active, unresolved.")]
    Open,
    /// Completed or fixed, with no further action required.
    #[schemars(description = "Done or fixed. No action left.")]
    Resolved,
    /// Acknowledged but will not be addressed.
    #[schemars(description = "Acknowledged. No fix planned.")]
    Wontfix,
    /// Postponed for later consideration.
    #[schemars(description = "Postponed for later review.")]
    Deferred,
}

/// Indicates the urgency or impact of a finding, issue, or task.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[schemars(description = "Impact or urgency of finding, issue, or task.")]
pub enum MemoryAttrSeverity {
    /// Requires immediate attention because it may block work or cause data loss.
    #[schemars(description = "Immediate attention. May block work or cause data loss.")]
    Critical,
    /// Significant impact that should be addressed soon.
    #[schemars(description = "Significant impact. Address soon.")]
    High,
    /// Noticeable impact that can be addressed on a normal schedule.
    #[schemars(description = "Noticeable impact. Can schedule.")]
    Medium,
    /// Minor impact that can be addressed when convenient.
    #[schemars(description = "Minor impact. Address when convenient.")]
    Low,
}

/// Relative priority of a task.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[schemars(description = "Relative task priority.")]
pub enum MemoryAttrPriority {
    /// Requires immediate attention because it blocks other work.
    #[schemars(description = "Immediate attention. Blocks other work.")]
    Urgent,
    /// Should be addressed soon.
    #[schemars(description = "Address soon.")]
    High,
    /// Can be scheduled normally.
    #[schemars(description = "Normal scheduling.")]
    Medium,
    /// Can be addressed when convenient.
    #[schemars(description = "Address when convenient.")]
    Low,
}

/// Outcome of an architectural or design decision.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[schemars(description = "Decision outcome.")]
pub enum MemoryAttrOutcome {
    /// Chosen and applied.
    Accepted,
    /// Evaluated and discarded.
    Rejected,
    /// Replaced by a later decision.
    #[schemars(description = "Replaced by later decision.")]
    Superseded,
    /// Postponed; not yet resolved.
    Deferred,
}

/// Execution phase of a plan.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Display,
    EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum MemoryAttrPhase {
    /// Still being drafted and not yet approved.
    #[schemars(description = "In preparation, not approved.")]
    Draft,
    /// Signed off and ready to execute.
    #[schemars(description = "Signed off. Ready to execute.")]
    Approved,
    /// Currently being carried out.
    #[schemars(description = "In progress.")]
    Active,
    /// Finished.
    Completed,
}

/// Optional metadata stored in the `attrs` column. Fields without values are omitted from JSON.
///
/// Use status and priority for tasks, status and severity for issues and findings, outcome and
/// reversibility for decisions, and phase for plans.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
#[schemars(
    description = "Typed metadata. All fields optional; omit unused fields.\n\n\
        Suggested fields by type:\n\
        - `task`: `status`, `priority`\n\
        - `issue`/`finding`: `status`, `severity`\n\
        - `decision`: `outcome`, `reversible`\n\
        - `plan`: `phase`"
)]
pub struct MemoryAttrs {
    /// Lifecycle state, most useful for tasks, issues, and findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Lifecycle state for tasks, issues, findings.")]
    pub status: Option<MemoryStatus>,
    /// Urgency or impact of an issue or finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Impact or urgency for issues and findings.")]
    pub severity: Option<MemoryAttrSeverity>,
    /// Scheduling priority of a task relative to other work.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Relative priority for tasks.")]
    pub priority: Option<MemoryAttrPriority>,
    /// Disposition of an architectural or design decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Outcome for `decision` records.")]
    pub outcome: Option<MemoryAttrOutcome>,
    /// Whether the decision can be reversed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Reversibility for `decision` records.")]
    pub reversible: Option<bool>,
    /// Current stage of a plan's execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Execution phase for `plan` records.")]
    pub phase: Option<MemoryAttrPhase>,
}

/// Holds owned data for a single row in a batch insert operation.
pub struct BatchInsertItem {
    /// Full text to embed and associate with this memory.
    pub content: String,
    /// Pre-computed embedding vector for `content`.
    pub embedding: Vec<f32>,
    /// Short label for list views.
    pub summary: String,
    /// Category labels.
    pub tags: Vec<String>,
    /// Background rationale.
    pub context: Option<String>,
    /// Finite base trust score; clamped to [0.0, 1.0] by the store.
    pub confidence: f64,
    /// Finite per-day confidence decay; clamped to [0.0, 1.0] by the store.
    pub decay_rate: f64,
    /// Memory type classification.
    pub memory_type: MemoryType,
    /// Type-specific extra fields; serialized to the attrs JSON column.
    pub attrs: MemoryAttrs,
    /// Outgoing directed links as (target id, kind) pairs.
    pub relations: Vec<(i64, String)>,
    /// External reference pointers.
    pub refs: Vec<String>,
}

/// One neighbor edge with the referenced memory object (if it still exists).
pub struct NeighborInfo {
    /// Memory id on the other end of the edge.
    pub other_id: i64,
    /// Relation kind (e.g. "caused_by", "blocks").
    pub kind: String,
    /// Compact memory summary for `other_id`; None when the target was deleted.
    pub memory: Option<MemorySummary>,
}

/// Immediate in-neighbors and out-neighbors of a single memory node.
#[derive(Default)]
pub struct Neighbors {
    /// Nodes this memory links to (outgoing edges).
    pub outgoing: Vec<NeighborInfo>,
    /// Nodes that link to this memory (incoming edges).
    pub incoming: Vec<NeighborInfo>,
    /// Whether matching outgoing edges were omitted.
    pub outgoing_truncated: bool,
    /// Whether matching incoming edges were omitted.
    pub incoming_truncated: bool,
}

/// Specifies which edge directions to follow during breadth-first graph traversal.
#[derive(Debug, Clone, Copy, Default, Deserialize, schemars::JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[schemars(description = "BFS traversal direction.")]
pub enum TraverseDirection {
    /// Follows outgoing edges only. This is the default.
    #[schemars(description = "Outgoing edges only (default).")]
    #[default]
    Out,
    /// Follows incoming edges only.
    #[schemars(description = "Incoming edges only.")]
    In,
    /// Follows both incoming and outgoing edges.
    #[schemars(description = "Incoming and outgoing edges.")]
    Both,
}

/// One node discovered during a BFS graph traversal.
pub struct TraverseNode {
    /// Compact memory summary at this node.
    pub memory: MemorySummary,
    /// BFS depth at which this node was first discovered (0 = start node).
    pub depth: u32,
    /// Relation kind that led to this node; None for the start node.
    pub via_kind: Option<String>,
}

/// Result of a BFS graph traversal from a starting node.
#[derive(Default)]
pub struct TraverseResult {
    /// Identifier of the node the traversal started from.
    pub start_id: i64,
    /// Returned nodes, ordered by depth then identifier.
    pub nodes: Vec<TraverseNode>,
    /// Returned edges as (from_id, to_id, kind), deduplicated.
    pub edges: Vec<(i64, i64, String)>,
    /// Whether the node or edge budget cut the traversal short.
    pub truncated: bool,
}

/// One step along a path between two memory nodes.
pub struct PathStep {
    /// Compact memory summary at this step.
    pub memory: MemorySummary,
    /// Kind of the edge that led to this node from the previous step; None for the start.
    pub via_kind: Option<String>,
}

/// One entry in the hub (most-connected nodes) ranking.
pub struct HubEntry {
    /// Memory id.
    pub id: i64,
    /// Short description for identification.
    pub summary: String,
    /// Memory type classification; None only for legacy rows.
    pub memory_type: Option<MemoryType>,
    /// Number of outgoing relation edges.
    pub out_degree: u32,
    /// Number of incoming relation edges.
    pub in_degree: u32,
}

/// Graph-level aggregate statistics.
pub struct GraphStats {
    /// Total memory count across the project.
    pub total_memories: u64,
    /// Count per memory type; None key = untyped memories.
    pub by_type: Vec<(Option<String>, u64)>,
    /// Total relation edges across the entire graph.
    pub total_relations: u64,
    /// All distinct relation kind labels present in the graph.
    pub relation_kinds: Vec<String>,
}
