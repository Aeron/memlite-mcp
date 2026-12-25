use rmcp::schemars;
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::{Map, Value};

use crate::db::{
    ListOrder, MemoryAttrOutcome, MemoryAttrPhase, MemoryAttrPriority, MemoryAttrSeverity,
    MemoryAttrs, MemoryStatus, MemoryType, TraverseDirection,
};

const MEMORY_TYPE_GUIDANCE: &str = "Classify content, not activity or source.\n\
    Research: external knowledge `reference`, codebase facts `project`, evaluations `finding`,\n\
    choices `decision`, unfinished research `task`.\n\
    Feedback: personal preferences `user`, shared rules `project`, work evaluations `finding`,\n\
    confirmed bugs `issue`.\n\
    Problem records: `finding` or `issue`. Remediation: `task`. Recommendation alone: `finding`.\n\
    Project-local assessments, defects, choices, actions, roadmaps: specific type, not `project`.\n\
    Kickoff and handoff: same `task` record. Link durable findings and decisions.\n\
    Uncertain facts: adjust `confidence`. Completion does not change type.";

fn deserialize_attrs<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<MemoryAttrs>, D::Error> {
    let Some(attrs) = Option::<Map<String, Value>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    // Keeping stored metadata permissive while rejecting unknown request keys
    const FIELDS: &[&str] = &[
        "status",
        "severity",
        "priority",
        "outcome",
        "reversible",
        "phase",
    ];
    if let Some(field) = attrs.keys().find(|field| !FIELDS.contains(&field.as_str())) {
        return Err(D::Error::unknown_field(field, FIELDS));
    }
    serde_json::from_value(Value::Object(attrs))
        .map(Some)
        .map_err(D::Error::custom)
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchParams {
    /// Natural-language query or literal text to find in memory content.
    #[schemars(
        description = "Natural-language query or literal text, e.g. owner/repo#123.",
        length(min = 1)
    )]
    pub query: String,
    /// Maximum number of results to return. The default is 10 and the maximum is 100.
    #[schemars(description = "Result limit (default 10, max 100).", range(max = 100))]
    pub limit: Option<u32>,
    /// Inclusive maximum cosine distance; smaller values mean closer matches.
    #[schemars(
        description = "Inclusive max cosine distance [0, 2]. Lower = closer. Omit for no cutoff.",
        range(min = 0.0, max = 2.0)
    )]
    pub max_distance: Option<f64>,
    /// Inclusive minimum confidence after time decay.
    #[schemars(
        description = "Inclusive min confidence after decay [0, 1]. Omit for no cutoff.",
        range(min = 0.0, max = 1.0)
    )]
    pub min_confidence: Option<f64>,
    /// Whether to include full context and content instead of the summary.
    /// By default, results are compact and include the summary.
    #[schemars(
        description = "Full context and content when true; compact blocks with summary when false (default)."
    )]
    pub include_content: Option<bool>,
    /// Tags that must all be present on a matching memory.
    #[schemars(description = "Tag filter. All given tags must match.")]
    pub tags: Option<Vec<String>>,
    /// Memory type that a result must match.
    #[schemars(description = "Exact memory type filter.")]
    pub memory_type: Option<MemoryType>,
    /// Lifecycle status that a result must match.
    #[schemars(description = "Exact lifecycle status filter.")]
    pub status: Option<MemoryStatus>,
    /// Severity that a result must match.
    #[schemars(description = "Exact severity filter.")]
    pub severity: Option<MemoryAttrSeverity>,
    /// Priority that a result must match.
    #[schemars(description = "Exact priority filter.")]
    pub priority: Option<MemoryAttrPriority>,
    /// Decision outcome that a result must match.
    #[schemars(description = "Exact decision outcome filter.")]
    pub outcome: Option<MemoryAttrOutcome>,
    /// Plan phase that a result must match.
    #[schemars(description = "Exact plan phase filter.")]
    pub phase: Option<MemoryAttrPhase>,
    /// Literal substring that must occur in at least one stored reference.
    /// Paths are not normalized, so use the same project-relative or root-prefixed form as stored.
    #[schemars(
        description = "Literal substring of any `refs` entry. No path normalization.\n\
            Use stored path form: project-relative or root-prefixed."
    )]
    pub refs_contain: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    /// Maximum number of results per page, capped at 100.
    /// The default is 20, or the number of identifiers supplied in `ids`.
    #[schemars(
        description = "Page size (default 20, or count of `ids` if given; max 100).",
        range(max = 100)
    )]
    pub limit: Option<u32>,
    /// Number of results to skip before returning a page. Defaults to zero.
    #[schemars(description = "Zero-based page offset (default 0).")]
    pub offset: Option<u32>,
    /// Timestamp used to sort results before pagination.
    #[schemars(
        description = "Newest first by `created_at` (default) or `updated_at`. Ties: larger identifier first."
    )]
    pub order_by: Option<ListOrder>,
    /// Up to 100 exact numeric memory identifiers to fetch.
    /// Missing records are omitted. The chosen timestamp order takes precedence over input order.
    #[schemars(
        description = "Exact numeric identifiers (max 100). Skip missing records. Use `order_by`, not input order.",
        length(max = 100)
    )]
    pub ids: Option<Vec<i64>>,
    /// Whether to include full context and content instead of the summary.
    /// Full results are returned by default. Pass `false` for compact results with the summary.
    #[schemars(
        description = "Full context and content, no summary, when true (default). Compact blocks with summary when false."
    )]
    pub include_content: Option<bool>,
    /// Tags that must all be present on a matching memory.
    #[schemars(description = "Tag filter. All given tags must match.")]
    pub tags: Option<Vec<String>>,
    /// Memory type that a result must match.
    #[schemars(description = "Exact memory type filter.")]
    pub memory_type: Option<MemoryType>,
    /// Lifecycle status that a result must match.
    #[schemars(description = "Exact lifecycle status filter.")]
    pub status: Option<MemoryStatus>,
    /// Severity that a result must match.
    #[schemars(description = "Exact severity filter.")]
    pub severity: Option<MemoryAttrSeverity>,
    /// Priority that a result must match.
    #[schemars(description = "Exact priority filter.")]
    pub priority: Option<MemoryAttrPriority>,
    /// Decision outcome that a result must match.
    #[schemars(description = "Exact decision outcome filter.")]
    pub outcome: Option<MemoryAttrOutcome>,
    /// Plan phase that a result must match.
    #[schemars(description = "Exact plan phase filter.")]
    pub phase: Option<MemoryAttrPhase>,
    /// Literal substring that must occur in at least one stored reference.
    /// Paths are not normalized, so use the same project-relative or root-prefixed form as stored.
    #[schemars(
        description = "Literal substring of any `refs` entry. No path normalization.\n\
            Use stored path form: project-relative or root-prefixed."
    )]
    pub refs_contain: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreItem {
    /// Full memory text. This is the only field used to generate the embedding.
    #[schemars(description = "Full text to embed and store.", length(min = 1))]
    pub content: String,
    /// One-sentence description for quick recall without reading the full content.
    #[schemars(
        description = "One sentence for quick recall. No repeat of full content.",
        length(min = 1)
    )]
    pub summary: String,
    /// Labels for grouping related memories. Reuse existing lowercase tags and prefer singular
    /// forms when natural, such as `architecture`, `auth`, and `bug`.
    #[schemars(
        description = "Grouping labels. Reuse lowercase tags, singular where natural: `architecture`, `auth`, `bug`."
    )]
    pub tags: Option<Vec<String>>,
    /// Rationale for this memory, including constraints and trade-offs that explain why it matters.
    #[schemars(description = "Rationale, constraints, trade-offs. Record why, not summary.")]
    pub context: Option<String>,
    /// Required category for the content itself, regardless of what activity or source produced it.
    /// Research can yield a `reference` for external knowledge, `project` for codebase facts,
    /// `finding` for an evaluation, `decision` for a choice, or `task` for unfinished work.
    /// Feedback can yield a `user` preference, a `project` rule, a `finding` about the work, or
    /// an `issue` for a confirmed bug.
    ///
    /// Use `finding` or `issue` for the problem and `task` for the remediation. A recommendation
    /// alone belongs to `finding`; a recorded choice belongs to `decision`. Use specific types
    /// for project-local work rather than classifying everything as `project`. Record uncertainty
    /// in `confidence`. Completing work does not change its type.
    #[schemars(description = format!("Required category. {MEMORY_TYPE_GUIDANCE}"))]
    pub memory_type: MemoryType,
    /// Initial confidence score in [0, 1]. Use 0.5 to 0.7 for speculation or inference, 0.8 to 0.9
    /// for information believed but not verified, and 1.0 for confirmed information (the default).
    #[schemars(
        description = "Base confidence [0, 1]. 0.5-0.7 speculative or inferred; 0.8-0.9 believed, not verified;\n\
            1.0 confirmed (default).",
        range(min = 0.0, max = 1.0)
    )]
    pub confidence: Option<f64>,
    /// Amount of confidence lost per day, in [0, 1]. The default is 0.0 for stable facts and
    /// decisions. Use 0.005 to 0.01 for slowly drifting details, 0.02 to 0.05 for environment state
    /// or workarounds, and 0.1 or more for time-sensitive information.
    #[schemars(
        description = "Daily confidence decay [0, 1]. 0.0 stable facts and decisions (default); 0.005-0.01 slow drift;\n\
            0.02-0.05 environment state or workarounds; 0.1+ time-sensitive.",
        range(min = 0.0, max = 1.0)
    )]
    pub decay_rate: Option<f64>,
    /// Optional metadata appropriate to the memory type. See [`MemoryAttrs`] for the fields.
    #[serde(default, deserialize_with = "deserialize_attrs")]
    #[schemars(
        description = "Typed metadata: `status` for tasks, findings, issues; `severity` for findings, issues;\n\
            `priority` for tasks; `outcome` and `reversible` for decisions; `phase` for plans."
    )]
    pub attrs: Option<MemoryAttrs>,
    /// Outgoing links to existing memories, keyed by target identifier with the relation kind as
    /// the value. Common kinds include `caused_by`, `causes`, `blocks`, `depends_on`, `supersedes`,
    /// `related_to`, and `duplicate_of`.
    #[schemars(
        description = "One-way links to existing memories: `{\"<target_id>\": \"<kind>\"}`.\n\
            Common kinds: `caused_by`, `causes`, `blocks`, `depends_on`, `supersedes`, `related_to`,\n\
            `duplicate_of`."
    )]
    pub relations: Option<std::collections::BTreeMap<String, String>>,
    /// External references such as file paths, symbols, URLs, and issue identifiers. Use
    /// project-relative file paths for a single project and prefix the project root directory
    /// name when working across multiple projects. References are stored as supplied.
    #[schemars(
        description = "External pointers: file paths, symbols, URLs, issue identifiers.\n\
            File paths: project-relative for one project; prefix root directory name for multiple projects.\n\
            Stored verbatim."
    )]
    pub refs: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreParams {
    /// Batch of 1 to 100 memories to store in a single transaction.
    #[schemars(
        description = "Memories to store (1-100 per call).",
        length(min = 1, max = 100)
    )]
    pub items: Vec<StoreItem>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteParams {
    /// Numeric identifier of the memory to delete, as returned by `memory_store` or `memory_list`.
    #[schemars(
        description = "Numeric identifier to delete (from `memory_store` or `memory_list`)."
    )]
    pub id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevalidateParams {
    /// Numeric identifiers of 1 to 100 memories to revalidate. Revalidation resets the decay
    /// clock without changing any other field.
    #[schemars(
        description = "Numeric identifiers to revalidate (1-100). Reset decay clock only.",
        length(min = 1, max = 100)
    )]
    pub ids: Vec<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NeighborsParams {
    /// Numeric identifier of the memory whose direct neighbors are requested.
    #[schemars(description = "Numeric identifier of seed memory.")]
    pub id: i64,
    /// Optional exact relation kind, such as `blocks` or `caused_by`. If omitted, all relation
    /// kinds are included.
    #[schemars(
        description = "Exact relation kind filter, e.g. `blocks`, `caused_by`. Omit for all kinds."
    )]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraverseParams {
    /// Numeric identifier of the memory where traversal begins.
    #[schemars(description = "Numeric identifier of start memory.")]
    pub start_id: i64,
    /// Maximum depth of the breadth-first traversal. The default is 2 and the maximum is 5.
    #[schemars(
        description = "BFS depth limit (default 2, max 5).",
        range(min = 1, max = 5)
    )]
    pub depth: Option<u32>,
    /// Optional exact relation kind. Traversal follows all kinds when this filter is omitted.
    #[schemars(description = "Exact relation kind filter. Omit to traverse all kinds.")]
    pub kind: Option<String>,
    /// Direction of edges to follow. Traversal follows only outgoing edges by default.
    #[schemars(
        description = "Edge direction: `out` (default, outgoing), `in` (incoming), or `both`."
    )]
    pub direction: Option<TraverseDirection>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathParams {
    /// Numeric identifier of the memory at the start of the path.
    #[schemars(description = "Numeric identifier of start memory.")]
    pub from_id: i64,
    /// Numeric identifier of the memory at the end of the path.
    #[schemars(description = "Numeric identifier of destination memory.")]
    pub to_id: i64,
    /// Maximum number of hops to search for a path. The default is 6 and the maximum is 10.
    #[schemars(
        description = "Hop limit (default 6, max 10).",
        range(min = 1, max = 10)
    )]
    pub max_hops: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HubsParams {
    /// Number of the most-connected memories to return. The default is 10 and the maximum is 50.
    #[schemars(
        description = "Hub count (default 10, max 50).",
        range(min = 1, max = 50)
    )]
    pub top_n: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateParams {
    /// Numeric identifier of the memory to update.
    #[schemars(description = "Numeric identifier to update.")]
    pub id: i64,
    /// Replacement text to embed and store. Supplying this field regenerates the embedding.
    #[schemars(
        description = "Replacement content. Triggers re-embedding.",
        length(min = 1)
    )]
    pub content: Option<String>,
    /// Replacement one-sentence summary. Blank values are rejected.
    #[schemars(description = "Replacement summary. No blank values.")]
    pub summary: Option<String>,
    /// Complete replacement set of tags. Pass an empty array to clear the existing tags. Reuse
    /// lowercase labels and prefer singular forms when natural.
    #[schemars(
        description = "Full replacement tags. `[]` clears. Reuse lowercase tags, singular where natural."
    )]
    pub tags: Option<Vec<String>>,
    /// Replacement context explaining the memory's rationale. An empty string clears the field.
    #[schemars(description = "Replacement rationale. Empty string clears.")]
    pub context: Option<String>,
    /// Replacement confidence score in [0, 1]. See [`StoreItem::confidence`] for example ranges.
    #[schemars(
        description = "Replacement confidence [0, 1]. 0.5-0.7 speculative or inferred; 0.8-0.9 believed, not verified;\n\
            1.0 confirmed.",
        range(min = 0.0, max = 1.0)
    )]
    pub confidence: Option<f64>,
    /// Replacement amount of confidence lost per day, in [0, 1]. See [`StoreItem::decay_rate`]
    /// for example rates.
    #[schemars(
        description = "Replacement daily confidence decay [0, 1]. 0.0 stable facts and decisions; 0.005-0.01 slow drift;\n\
            0.02-0.05 environment state or workarounds; 0.1+ time-sensitive.",
        range(min = 0.0, max = 1.0)
    )]
    pub decay_rate: Option<f64>,
    /// Replacement category for the memory's content. See [`StoreItem::memory_type`] for
    /// classification guidance.
    #[schemars(description = format!("Replacement category. {MEMORY_TYPE_GUIDANCE}"))]
    pub memory_type: Option<MemoryType>,
    /// Complete replacement set of typed metadata. An empty object clears it. See
    /// [`MemoryAttrs`] for which fields apply to each memory type.
    #[serde(default, deserialize_with = "deserialize_attrs")]
    #[schemars(
        description = "Full replacement metadata. `{}` clears. `status` for tasks, findings, issues;\n\
            `severity` for findings, issues; `priority` for tasks; `outcome` and `reversible` for decisions;\n\
            `phase` for plans."
    )]
    pub attrs: Option<MemoryAttrs>,
    /// Complete replacement set of outgoing links. An empty object clears them. See
    /// [`StoreItem::relations`] for the representation and common relation kinds.
    #[schemars(
        description = "Full replacement one-way links to existing memories: `{\"<target_id>\": \"<kind>\"}`. `{}` clears.\n\
            Common kinds: `caused_by`, `causes`, `blocks`, `depends_on`, `supersedes`, `related_to`,\n\
            `duplicate_of`."
    )]
    pub relations: Option<std::collections::BTreeMap<String, String>>,
    /// Complete replacement set of external references. An empty array clears them. See
    /// [`StoreItem::refs`] for file path conventions.
    #[schemars(
        description = "Full replacement pointers: file paths, symbols, URLs, issue identifiers. `[]` clears.\n\
            File paths: project-relative for one project; prefix root directory name for multiple projects.\n\
            Stored verbatim."
    )]
    pub refs: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_deserialize_closed_vocabularies() {
        let fields = [
            ("memory_type", "project"),
            ("status", "resolved"),
            ("severity", "high"),
            ("priority", "urgent"),
            ("outcome", "accepted"),
            ("phase", "active"),
        ];
        for (field, value) in fields {
            for (value, valid) in [(value, true), ("unknown", false)] {
                let mut input = json!({});
                input[field] = json!(value);
                assert_eq!(
                    serde_json::from_value::<ListParams>(input.clone()).is_ok(),
                    valid
                );
                input["query"] = json!("memory");
                assert_eq!(serde_json::from_value::<SearchParams>(input).is_ok(), valid);
            }
        }
    }

    #[test]
    fn store_and_update_deserialize_memory_types() {
        for memory_type in [
            "user",
            "project",
            "reference",
            "task",
            "finding",
            "issue",
            "decision",
            "plan",
        ] {
            assert!(serde_json::from_value::<StoreParams>(json!({
                "items": [{"content": "content", "summary": "summary", "memory_type": memory_type}]
            })).is_ok());
            assert!(
                serde_json::from_value::<UpdateParams>(
                    json!({"id": 1, "memory_type": memory_type})
                )
                .is_ok()
            );
        }
        for memory_type in ["", "unknown", "Project", "research", "feedback"] {
            assert!(serde_json::from_value::<StoreParams>(json!({
                "items": [{"content": "content", "summary": "summary", "memory_type": memory_type}]
            })).is_err());
            assert!(
                serde_json::from_value::<UpdateParams>(
                    json!({"id": 1, "memory_type": memory_type})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn parameter_schemas_expose_memory_type_guidance() {
        for (schema, description_path) in [
            (
                serde_json::to_value(schemars::schema_for!(StoreParams)).unwrap(),
                "/$defs/StoreItem/properties/memory_type/description",
            ),
            (
                serde_json::to_value(schemars::schema_for!(UpdateParams)).unwrap(),
                "/properties/memory_type/description",
            ),
        ] {
            let description = schema.pointer(description_path).unwrap().as_str().unwrap();
            for guidance in [
                "Classify content, not activity or source",
                "Research:",
                "Feedback:",
                "Problem records: `finding` or `issue`",
                "Recommendation alone: `finding`",
                "specific type, not `project`",
                "Kickoff and handoff: same `task`",
                "Uncertain facts: adjust `confidence`",
                "Completion does not change type",
            ] {
                assert!(description.contains(guidance), "missing {guidance}");
            }

            // Checking shared type boundaries alongside field-level guidance
            let types = schema["$defs"]["MemoryType"].to_string();
            for guidance in [
                "Shared repo rules: `project`",
                "Choice rationale: `decision`",
                "research synthesis",
                "unfinished research",
                "Kickoff and handoff: same `task`",
                "Confirmed defect: `issue`",
                "Remediation action: `task`",
                "Recommendation alone: `finding`",
                "Single action: `task`",
            ] {
                assert!(types.contains(guidance), "missing {guidance}");
            }
        }
    }

    #[test]
    fn parameter_schemas_reference_domain_enums() {
        let schema = serde_json::to_value(schemars::schema_for!(SearchParams)).unwrap();
        for name in [
            "MemoryType",
            "MemoryStatus",
            "MemoryAttrSeverity",
            "MemoryAttrPriority",
            "MemoryAttrOutcome",
            "MemoryAttrPhase",
        ] {
            assert!(schema["$defs"][name].is_object(), "missing {name} schema");
        }
        let schema = serde_json::to_value(schemars::schema_for!(TraverseParams)).unwrap();
        assert!(schema["$defs"]["TraverseDirection"].is_object());
    }
}
