use anyhow::{Result, bail};

use crate::db::types::{
    MemoryAttrOutcome, MemoryAttrPhase, MemoryAttrPriority, MemoryAttrSeverity, MemoryAttrs,
    MemoryStatus, MemoryType,
};

/// Holds the optional metadata fields for inserting a new memory row.
#[cfg(test)]
pub struct InsertOptions<'a> {
    /// Short label for list views.
    pub summary: &'a str,
    /// Category labels stored as a JSON array.
    pub tags: &'a [String],
    /// Background rationale for the memory.
    pub context: Option<&'a str>,
    /// Base trust score in [0.0, 1.0]; defaults to 1.0.
    pub confidence: Option<f64>,
    /// Per-day confidence decay in [0.0, 1.0]; defaults to 0.0.
    pub decay_rate: Option<f64>,
    /// Classification of the memory's origin or intended use.
    pub memory_type: MemoryType,
    /// Type-specific extra fields; None stores an empty attrs object '{}'.
    pub attrs: Option<MemoryAttrs>,
    /// Outgoing directed links as (target id, kind) pairs; defaults to empty.
    pub relations: &'a [(i64, String)],
    /// External reference pointers; defaults to empty.
    pub refs: &'a [String],
}

#[cfg(test)]
impl Default for InsertOptions<'_> {
    fn default() -> Self {
        Self {
            summary: "test memory",
            tags: &[],
            context: None,
            confidence: None,
            decay_rate: None,
            memory_type: MemoryType::default(),
            attrs: None,
            relations: &[],
            refs: &[],
        }
    }
}

/// Holds the fields that can be updated on an existing memory row.
#[derive(Default)]
pub struct UpdateOptions<'a> {
    /// Replacement content; requires a replacement embedding when provided.
    pub content: Option<&'a str>,
    /// Replacement summary; blank values are rejected.
    pub summary: Option<&'a str>,
    /// Replacement tags.
    pub tags: Option<&'a [String]>,
    /// Replacement embedding vector.
    pub embedding: Option<&'a [f32]>,
    /// Replacement context; pass Some("") to clear.
    pub context: Option<&'a str>,
    /// Finite replacement confidence score; clamped to [0.0, 1.0].
    pub confidence: Option<f64>,
    /// Finite replacement per-day decay rate; clamped to [0.0, 1.0].
    pub decay_rate: Option<f64>,
    /// Replacement memory type.
    pub memory_type: Option<MemoryType>,
    /// Replacement attrs; replaces the full set when Some, pass Some(MemoryAttrs::default()) to clear.
    pub attrs: Option<MemoryAttrs>,
    /// Replacement outgoing relations as (target id, kind) pairs; replaces the full set when provided.
    pub relations: Option<&'a [(i64, String)]>,
    /// Replacement external reference pointers; replaces the full set when provided.
    pub refs: Option<&'a [String]>,
}

/// Optional score cutoffs for search candidates.
#[derive(Default)]
pub struct SearchCutoffs {
    /// Inclusive upper bound on cosine distance: 0 is closest, 2 is farthest.
    pub max_distance: Option<f64>,
    /// Inclusive lower bound on confidence after decay.
    pub min_confidence: Option<f64>,
}

impl SearchCutoffs {
    /// Rejects non-finite or out-of-range search cutoffs.
    pub fn validate(&self) -> Result<()> {
        if self
            .max_distance
            .is_some_and(|value| !(0.0..=2.0).contains(&value))
        {
            bail!("max_distance must be between 0 and 2");
        }
        if self
            .min_confidence
            .is_some_and(|value| !(0.0..=1.0).contains(&value))
        {
            bail!("min_confidence must be between 0 and 1");
        }
        Ok(())
    }
}

/// Timestamp used for newest-first list results.
#[derive(
    Clone, Copy, Debug, Default, serde::Deserialize, schemars::JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum ListOrder {
    #[default]
    CreatedAt,
    UpdatedAt,
}

impl ListOrder {
    /// Returns a fixed SQL column name for the requested order.
    pub(super) const fn column(self) -> &'static str {
        match self {
            Self::CreatedAt => "created_at",
            Self::UpdatedAt => "updated_at",
        }
    }
}

/// Shared pre-filter options for search and list queries.
#[derive(Default)]
pub struct FilterOptions<'a> {
    /// Restricts results to the given row identifiers.
    pub ids: Option<&'a [i64]>,
    /// Restricts results to those carrying all of the given tags (hard AND).
    pub tags: Option<&'a [String]>,
    /// Restricts results to the given memory type.
    pub memory_type: Option<MemoryType>,
    /// Restricts results to the given lifecycle status.
    pub status: Option<MemoryStatus>,
    /// Restricts results to the given severity level.
    pub severity: Option<MemoryAttrSeverity>,
    /// Restricts results to the given priority level.
    pub priority: Option<MemoryAttrPriority>,
    /// Restricts results to the given decision outcome.
    pub outcome: Option<MemoryAttrOutcome>,
    /// Restricts results to the given plan phase.
    pub phase: Option<MemoryAttrPhase>,
    /// Restricts results to memories whose refs array contains this substring.
    pub refs_contain: Option<&'a str>,
}
