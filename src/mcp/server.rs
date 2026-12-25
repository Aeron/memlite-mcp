use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router,
};

use super::params::{
    DeleteParams, EmptyParams, HubsParams, ListParams, NeighborsParams, PathParams,
    RevalidateParams, SearchParams, StoreParams, TraverseParams, UpdateParams,
};
use crate::{
    db::{
        BatchInsertItem, FilterOptions, MemoryStore, SearchCutoffs, TraverseResult, UpdateOptions,
        validate_unique_relation_targets,
    },
    embedding::EmbeddingService,
    output::{
        hubs_json, neighbors_json, path_json, render_compact_list_results, render_list_results,
        render_search_results, render_toon, stats_json, traverse_json,
    },
    worker::ProjectHandle,
};

/// Initial instructions for the MCP client (caveman style).
const INSTRUCTIONS: &str = include_str!("instructions.md");

pub struct MemServer {
    project: Arc<ProjectHandle>,

    tool_router: ToolRouter<MemServer>,
}

#[tool_router]
impl MemServer {
    pub(crate) fn new(project: Arc<ProjectHandle>) -> Self {
        Self {
            project,
            tool_router: Self::tool_router(),
        }
    }

    /// Opens or returns project storage.
    async fn open_store(&self) -> Result<&MemoryStore, McpError> {
        self.project
            .open_store()
            .await
            .map_err(ServerError::StoreOpen)
            .map_err(McpError::from)
    }

    /// Returns project storage only when its database exists.
    async fn store_if_present(&self) -> Result<Option<&MemoryStore>, McpError> {
        self.project
            .store_if_present()
            .await
            .map_err(ServerError::StoreOpen)
            .map_err(McpError::from)
    }

    /// Returns project embedding inference.
    fn embedding(&self) -> &EmbeddingService {
        self.project.embedding()
    }

    /// Embeds each item and inserts all rows in a single transaction.
    ///
    /// Embeds all items through one batched FastEmbed call. Returns identifiers in input order.
    /// Fails atomically: if any item is invalid or any insert fails, nothing is written.
    #[tool(
        description = "Work may span sessions? Store one open `task`: goal, constraints, done checks. \
            After work, store what saves future effort, even with no code changes: \
            findings from evaluations, audits, or reviews (`finding`); decisions + why; non-obvious facts; \
            confirmed bugs + cause/fix (`issue`); constraints, preferences, reusable research. \
            Store 1-100 memories. One embedding batch request; atomic insert. TOON object: `ids` in input order. \
            Call `memory_tags` to reuse tags, then `memory_search` for same concept. \
            Distance <0.15? Fetch full record. Update only if same core record."
    )]
    async fn memory_store(
        &self,
        Parameters(mut p): Parameters<StoreParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.items.is_empty() {
            return tool_err("items must not be empty");
        }
        if p.items.len() > 100 {
            return tool_err(format!("too many items: {} (maximum 100)", p.items.len()));
        }

        // Validating cheap fields before embedding anything
        let mut parsed_relations: Vec<Vec<(i64, String)>> = Vec::with_capacity(p.items.len());
        for (i, item) in p.items.iter_mut().enumerate() {
            if item.content.trim().is_empty() {
                return tool_err(format!("item {i}: content must not be blank"));
            }
            if item.summary.trim().is_empty() {
                return tool_err(format!("item {i}: summary must not be blank"));
            }
            let rels = match parse_relations(item.relations.take().unwrap_or_default()) {
                Ok(r) => r,
                Err(msg) => return tool_err(format!("item {i}: {msg}")),
            };
            parsed_relations.push(rels);
        }

        // Validating existing storage before loading the embedding model
        let store = self.store_if_present().await?;
        if store.is_none()
            && parsed_relations
                .iter()
                .any(|relations| !relations.is_empty())
        {
            return tool_err("relation targets must already exist; the project has no database");
        }

        // Moving content through inference to avoid cloning every stored string
        let contents = p
            .items
            .iter_mut()
            .map(|item| std::mem::take(&mut item.content))
            .collect();
        let (contents, embeddings) = self
            .embedding()
            .embed_batch_owned(contents)
            .await
            .map_err(ServerError::Embed)?;

        // Assembling values from vectors whose lengths were checked during embedding
        let batch_items: Vec<BatchInsertItem> = p
            .items
            .into_iter()
            .zip(contents)
            .zip(embeddings)
            .zip(parsed_relations)
            .map(
                |(((item, content), embedding), relations)| BatchInsertItem {
                    content,
                    embedding,
                    summary: item.summary,
                    tags: item.tags.unwrap_or_default(),
                    context: item.context,
                    confidence: item.confidence.unwrap_or(1.0),
                    decay_rate: item.decay_rate.unwrap_or(0.0),
                    memory_type: item.memory_type,
                    attrs: item.attrs.unwrap_or_default(),
                    relations,
                    refs: item.refs.unwrap_or_default(),
                },
            )
            .collect();

        let store = match store {
            Some(store) => store,
            None => self.open_store().await?,
        };
        let ids = store
            .insert_batch(batch_items)
            .await
            .map_err(ServerError::StoreOp)?;

        tool_ok(serde_json::json!({ "ids": ids }))
    }

    /// Embeds `query` and combines cosine rank with verified text matches.
    ///
    /// Skips embedding when no database exists or the result limit is zero.
    #[tool(
        description = "Search before investigation, debugging, implementation, evaluation, audit, or review. \
            Recall prior findings, decisions, facts, constraints, and bug fixes. Check against current evidence. \
            Combines cosine rank with rare, verified phrase and term matches in content. \
            Literal matches need not come first. Distances may be out of order. \
            Pre-ranking cutoffs (optional): `max_distance`, `min_confidence`. \
            Distance: <0.15 likely same concept; 0.15 to <0.40 related; 0.40-0.70 weak; >0.70 unrelated. \
            `effective_confidence`: >=0.8 reliable; 0.5 to <0.8 recheck for key decisions; <0.5 confirm before use. \
            Compact blocks with summary by default. `include_content=true`: full context and content, no summary."
    )]
    async fn memory_search(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.query.trim().is_empty() {
            return tool_err("query must not be blank");
        }
        let cutoffs = SearchCutoffs {
            max_distance: p.max_distance,
            min_confidence: p.min_confidence,
        };
        if let Err(error) = cutoffs.validate() {
            return tool_err(error);
        }
        let limit = p.limit.unwrap_or(10).min(100);
        let store = match self.store_if_present().await? {
            Some(store) if limit != 0 => store,
            _ => return tool_text("memories: 0".to_owned()),
        };
        let (query, embedding) = self
            .embedding()
            .embed_owned(p.query)
            .await
            .map_err(ServerError::Embed)?;
        let results = store
            .search(
                &query,
                &embedding,
                FilterOptions {
                    ids: None,
                    tags: p.tags.as_deref(),
                    memory_type: p.memory_type,
                    status: p.status,
                    severity: p.severity,
                    priority: p.priority,
                    outcome: p.outcome,
                    phase: p.phase,
                    refs_contain: p.refs_contain.as_deref(),
                },
                limit,
                cutoffs,
            )
            .await
            .map_err(ServerError::StoreOp)?;

        tool_text(render_search_results(
            &results,
            p.include_content.unwrap_or(false),
        ))
    }

    /// Returns memories ordered newest first with optional filters and pagination.
    #[tool(
        description = "List memories, newest first. `order_by`: `created_at` (default) or `updated_at`. \
            Resume work? Filter `memory_type=task` + `status=open`; sort by `updated_at`. Scope with `tags` or `refs_contain`. \
            Page with `limit` and `offset`. Fetch exact records with `ids`. \
            `include_content=true` (default): full context and content, no summary. `false`: compact blocks with summary. \
            `effective_confidence`: >=0.8 reliable; 0.5 to <0.8 recheck for key decisions; <0.5 confirm before use."
    )]
    async fn memory_list(
        &self,
        Parameters(p): Parameters<ListParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.ids.as_ref().is_some_and(|ids| ids.len() > 100) {
            return tool_err("too many ids (maximum 100)");
        }
        let limit = p
            .limit
            .unwrap_or_else(|| p.ids.as_ref().map_or(20, |ids| ids.len() as u32))
            .min(100);
        let offset = p.offset.unwrap_or(0);
        let order = p.order_by.unwrap_or_default();
        let Some(store) = self.store_if_present().await? else {
            return tool_text("memories: 0".to_owned());
        };
        let filter = FilterOptions {
            ids: p.ids.as_deref(),
            tags: p.tags.as_deref(),
            memory_type: p.memory_type,
            status: p.status,
            severity: p.severity,
            priority: p.priority,
            outcome: p.outcome,
            phase: p.phase,
            refs_contain: p.refs_contain.as_deref(),
        };
        if p.include_content.unwrap_or(true) {
            let memories = store
                .list(filter, limit, offset, order)
                .await
                .map_err(ServerError::StoreOp)?;
            tool_text(render_list_results(&memories, true))
        } else {
            let memories = store
                .list_compact(filter, limit, offset, order)
                .await
                .map_err(ServerError::StoreOp)?;
            tool_text(render_compact_list_results(&memories))
        }
    }

    /// Returns each distinct tag with its occurrence count, ordered by frequency.
    #[tool(
        description = "List all tags and counts as TOON object. Call before `memory_store`; reuse tags, avoid synonyms."
    )]
    async fn memory_tags(
        &self,
        Parameters(_p): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(serde_json::json!({}));
        };
        let tags = store.tags().await.map_err(ServerError::StoreOp)?;

        let body = serde_json::Value::Object(
            tags.into_iter()
                .map(|(tag, count)| (tag, serde_json::Value::from(count)))
                .collect(),
        );
        tool_ok(body)
    }

    /// Removes the memory with the given row identifier; returns whether a row was deleted.
    #[tool(
        description = "Delete memory by numeric `id` only if fully obsolete or factually wrong. Keep history: use `memory_update` with `attrs.status=resolved` for completed tasks, findings, or issues. TOON object: `deleted`, `id`."
    )]
    async fn memory_delete(
        &self,
        Parameters(p): Parameters<DeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let deleted = match self.store_if_present().await? {
            Some(store) => store.delete(p.id).await.map_err(ServerError::StoreOp)?,
            None => false,
        };
        tool_ok(serde_json::json!({ "deleted": deleted, "id": p.id }))
    }

    /// Updates one or more fields of an existing memory, re-embedding when `content` changes.
    #[tool(
        description = "Update memory by `id`. Handoff: update same `task` with progress, checks, blockers, next step. \
            Done? Set `attrs.status=resolved`; keep other attrs. \
            Pass only fields to change; at least one required. Each update resets decay clock. \
            Re-embed if `content` provided. No blank content or summary."
    )]
    async fn memory_update(
        &self,
        Parameters(mut p): Parameters<UpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.content.is_none()
            && p.summary.is_none()
            && p.tags.is_none()
            && p.context.is_none()
            && p.confidence.is_none()
            && p.decay_rate.is_none()
            && p.memory_type.is_none()
            && p.attrs.is_none()
            && p.relations.is_none()
            && p.refs.is_none()
        {
            return tool_err(
                "at least one of content, summary, tags, context, confidence, decay_rate, memory_type, attrs, relations, or refs must be provided",
            );
        }

        if p.content
            .as_ref()
            .is_some_and(|content| content.trim().is_empty())
        {
            return tool_err("content must not be blank");
        }
        if p.summary
            .as_ref()
            .is_some_and(|summary| summary.trim().is_empty())
        {
            return tool_err("summary must not be blank");
        }

        let update_attrs = p.attrs;
        let update_relations = match p.relations.take().map(parse_relations).transpose() {
            Ok(relations) => relations,
            Err(message) => return tool_err(message),
        };
        let Some(store) = self.store_if_present().await? else {
            return tool_err(format!("no memory found with id {}", p.id));
        };
        if !store.contains(p.id).await.map_err(ServerError::StoreOp)? {
            return tool_err(format!("no memory found with id {}", p.id));
        }

        // Moving changed content through inference without an extra allocation
        let new_embedding = if let Some(content) = p.content.take() {
            let (content, embedding) = self
                .embedding()
                .embed_owned(content)
                .await
                .map_err(ServerError::Embed)?;
            p.content = Some(content);
            Some(embedding)
        } else {
            None
        };
        let update_refs = p.refs.as_deref();
        let updated = store
            .update(
                p.id,
                UpdateOptions {
                    content: p.content.as_deref(),
                    summary: p.summary.as_deref(),
                    tags: p.tags.as_deref(),
                    embedding: new_embedding.as_deref(),
                    context: p.context.as_deref(),
                    confidence: p.confidence,
                    decay_rate: p.decay_rate,
                    memory_type: p.memory_type,
                    attrs: update_attrs,
                    relations: update_relations.as_deref(),
                    refs: update_refs,
                },
            )
            .await
            .map_err(ServerError::StoreOp)?;

        if updated {
            tool_ok(serde_json::json!({ "updated": true, "id": p.id }))
        } else {
            tool_err(format!("no memory found with id {}", p.id))
        }
    }

    /// Resets the decay clock on multiple memories in a single operation.
    #[tool(
        description = "Reset decay clock (`last_seen_at` = now) for given `ids`. No other changes. Use after confirming memories still accurate. TOON object: `revalidated` count."
    )]
    async fn memory_revalidate(
        &self,
        Parameters(p): Parameters<RevalidateParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.ids.is_empty() {
            return tool_err("ids must not be empty");
        }
        if p.ids.len() > 100 {
            return tool_err("too many ids (maximum 100)");
        }
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(serde_json::json!({ "revalidated": 0 }));
        };
        let count = store
            .revalidate_batch(&p.ids)
            .await
            .map_err(ServerError::StoreOp)?;
        tool_ok(serde_json::json!({ "revalidated": count }))
    }

    /// Returns the direct neighbors of a memory: nodes it links to and nodes that link to it.
    #[tool(
        description = "One hop in and out from memory `id`. Optional `kind` filter. TOON object: `outgoing` and `incoming` rows (`id`, `kind`, `memory_type`, `summary`). Up to 250 rows each; check `outgoing_truncated` and `incoming_truncated`. Fetch full records with `memory_list(ids=[...])`."
    )]
    async fn memory_neighbors(
        &self,
        Parameters(p): Parameters<NeighborsParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(neighbors_json(Default::default()));
        };
        let neighbors = store
            .neighbors(p.id, p.kind.as_deref())
            .await
            .map_err(ServerError::StoreOp)?;

        tool_ok(neighbors_json(neighbors))
    }

    /// BFS traversal from a starting memory node.
    #[tool(
        description = "Walk graph breadth-first from `start_id` up to `depth`. `direction`: `out` (default, outgoing), `in` (incoming), `both`. Optional `kind` filter. TOON object: up to 250 compact `nodes`, 500 unique `edges`, and `truncated`. Fetch full records with `memory_list(ids=[...])`."
    )]
    async fn memory_traverse(
        &self,
        Parameters(p): Parameters<TraverseParams>,
    ) -> Result<CallToolResult, McpError> {
        let depth = p.depth.unwrap_or(2);
        if !(1..=5).contains(&depth) {
            return tool_err("depth must be between 1 and 5");
        }
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(traverse_json(TraverseResult {
                start_id: p.start_id,
                ..Default::default()
            }));
        };
        let direction = p.direction.unwrap_or_default();
        let result = store
            .traverse(p.start_id, depth, p.kind.as_deref(), direction)
            .await
            .map_err(ServerError::StoreOp)?;

        tool_ok(traverse_json(result))
    }

    /// Finds the shortest directed path between two memory nodes.
    #[tool(
        description = "Find shortest directed path from `from_id` to `to_id`. Outgoing edges only. TOON object: `found`, `path` with compact nodes and edge kinds. Fetch full records with `memory_list(ids=[...])`."
    )]
    async fn memory_path(
        &self,
        Parameters(p): Parameters<PathParams>,
    ) -> Result<CallToolResult, McpError> {
        let max_hops = p.max_hops.unwrap_or(6);
        if !(1..=10).contains(&max_hops) {
            return tool_err("max_hops must be between 1 and 10");
        }
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(serde_json::json!({"found": false, "path": []}));
        };
        let result = store
            .path(p.from_id, p.to_id, max_hops)
            .await
            .map_err(ServerError::StoreOp)?;

        tool_ok(path_json(result))
    }

    /// Returns the most-connected memories ranked by total relation degree.
    #[tool(
        description = "Rank memories by total edge count (incoming + outgoing). Return up to `top_n` hubs. Use early to orient in unfamiliar project."
    )]
    async fn memory_hubs(
        &self,
        Parameters(p): Parameters<HubsParams>,
    ) -> Result<CallToolResult, McpError> {
        let top_n = p.top_n.unwrap_or(10);
        if !(1..=50).contains(&top_n) {
            return tool_err("top_n must be between 1 and 50");
        }
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(serde_json::json!([]));
        };
        let entries = store.hubs(top_n).await.map_err(ServerError::StoreOp)?;
        tool_ok(hubs_json(entries))
    }

    /// Returns graph-level aggregate statistics.
    #[tool(
        description = "Check graph size and mix. TOON object: `total_memories`, `by_type` counts, `total_relations`, distinct `relation_kinds`. Project-wide, not per agent."
    )]
    async fn memory_stats(
        &self,
        Parameters(_p): Parameters<EmptyParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(store) = self.store_if_present().await? else {
            return tool_ok(serde_json::json!({
                "total_memories": 0,
                "by_type": {},
                "total_relations": 0,
                "relation_kinds": [],
            }));
        };
        let stats = store.graph_stats().await.map_err(ServerError::StoreOp)?;
        tool_ok(stats_json(stats))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MemServer {
    fn get_info(&self) -> ServerConfig {
        server_info()
    }
}

pub(crate) fn server_info() -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new("memlite", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS.to_string())
}

/// Encodes compact structured output as TOON text.
fn tool_ok(value: serde_json::Value) -> Result<CallToolResult, McpError> {
    let body = render_toon(value).map_err(ServerError::ToonEncode)?;
    tool_text(body)
}

/// Wraps already-formatted successful tool text.
fn tool_text(body: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

/// Wraps a message as a tool-level error result (distinct from an MCP protocol error).
fn tool_err(msg: impl std::fmt::Display) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        msg.to_string(),
    )]))
}

/// Converts a relations map into unique numeric target and kind pairs.
fn parse_relations(
    map: std::collections::BTreeMap<String, String>,
) -> Result<Vec<(i64, String)>, String> {
    let mut result = Vec::with_capacity(map.len());
    for (key, kind) in map {
        let id = key.parse::<i64>().map_err(|_| {
            format!("relations key {key} is not a valid memory id; expected a numeric id")
        })?;
        if id <= 0 {
            return Err(format!(
                "relations key {key} is not a valid memory id; expected a positive numeric id"
            ));
        }
        if kind.trim().is_empty() {
            return Err(format!("relations[{key}]: kind must be a non-empty string"));
        }
        result.push((id, kind));
    }
    validate_unique_relation_targets(&result).map_err(|error| error.to_string())?;
    Ok(result)
}

/// Typed errors produced at the MCP boundary, converted to [`McpError`] via [`From`].
enum ServerError {
    /// [`MemoryStore::open`] failed (permissions, corruption, disk full, etc.).
    StoreOpen(anyhow::Error),
    /// A database query or write operation failed after the store was open.
    StoreOp(anyhow::Error),
    /// The embedding model failed to produce a vector for the given text.
    Embed(anyhow::Error),
    /// TOON output encoding failure.
    ToonEncode(serde_toon::Error),
}

impl From<ServerError> for McpError {
    fn from(e: ServerError) -> McpError {
        McpError::internal_error(
            match e {
                ServerError::StoreOpen(e) => format!("failed to open database: {e:#}"),
                ServerError::StoreOp(e) => format!("database operation failed: {e:#}"),
                ServerError::Embed(e) => format!("embedding failed: {e:#}"),
                ServerError::ToonEncode(e) => format!("TOON encoding failed: {e}"),
            },
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{
        cli::Cli,
        db::MemoryType,
        mcp::params::StoreItem,
        worker::{ProjectSpec, Registry},
    };

    async fn test_server() -> MemServer {
        let Cli { config, .. } = Cli::try_parse_from([
            "memlite",
            "serve",
            "--project-path",
            "/tmp/memlite-mcp-server-test",
            "--db-dir",
            "/tmp/memlite-mcp-server-test-db",
        ])
        .unwrap();
        let project_path = config.resolve_project_path(&[]).unwrap();
        let spec = ProjectSpec::new(&config, project_path);
        let project = Registry::default().project(&spec).unwrap();
        MemServer::new(project)
    }

    fn result_text(result: &CallToolResult) -> &str {
        let ContentBlock::Text(content) = &result.content[0] else {
            panic!("expected text tool content")
        };
        &content.text
    }

    #[test]
    fn server_errors_preserve_causes() {
        for error in [
            ServerError::StoreOpen(anyhow::anyhow!("disk full").context("opening store")),
            ServerError::StoreOp(anyhow::anyhow!("disk full").context("writing memory")),
            ServerError::Embed(anyhow::anyhow!("model failed").context("embedding task")),
        ] {
            let error = McpError::from(error);
            assert!(error.message.contains("disk full") || error.message.contains("model failed"));
        }
    }

    #[test]
    fn structured_tool_output_compacts_and_round_trips_as_toon() {
        for (input, expected) in [
            (serde_json::json!({}), serde_json::json!({})),
            (serde_json::json!([]), serde_json::json!([])),
            (
                serde_json::json!({"ids": [1, 2]}),
                serde_json::json!({"ids": [1, 2]}),
            ),
            (
                serde_json::json!({
                    "rows": [{"id": 1, "attrs": {}, "summary": null}],
                    "empty": [],
                    "nested": {"empty": {}, "missing": null},
                    "zero": 0,
                    "blank": "",
                }),
                serde_json::json!({"rows": [{"id": 1}], "zero": 0, "blank": ""}),
            ),
        ] {
            let result = tool_ok(input).unwrap();
            let actual: serde_json::Value = serde_toon::from_str(result_text(&result)).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn structured_tool_output_uses_canonical_toon_arrays() {
        for (input, text) in [
            (serde_json::json!([]), "[]"),
            (serde_json::json!({"ids": [1, 2]}), "ids[2]: 1,2"),
        ] {
            let result = tool_ok(input.clone()).unwrap();
            assert_eq!(result_text(&result), text);
            let actual: serde_json::Value = serde_toon::from_str(result_text(&result)).unwrap();
            assert_eq!(actual, input);
        }
    }

    #[tokio::test]
    async fn memory_store_rejects_blank_summary_before_embedding() {
        let result = test_server()
            .await
            .memory_store(Parameters(StoreParams {
                items: vec![StoreItem {
                    content: "content".to_owned(),
                    summary: "  ".to_owned(),
                    tags: None,
                    context: None,
                    memory_type: MemoryType::Project,
                    confidence: None,
                    decay_rate: None,
                    attrs: None,
                    relations: None,
                    refs: None,
                }],
            }))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result_text(&result), "item 0: summary must not be blank");
    }

    #[tokio::test]
    async fn memory_search_rejects_invalid_cutoffs() {
        let server = test_server().await;
        for (field, value, error) in [
            ("max_distance", 2.1, "max_distance must be between 0 and 2"),
            (
                "min_confidence",
                -0.1,
                "min_confidence must be between 0 and 1",
            ),
        ] {
            let mut args = serde_json::json!({"query": "rust"});
            args[field] = value.into();
            let params = serde_json::from_value(args).unwrap();
            let result = server.memory_search(Parameters(params)).await.unwrap();
            assert_eq!(result.is_error, Some(true));
            assert_eq!(result_text(&result), error);
        }
    }

    #[tokio::test]
    async fn memory_delete_reports_missing_memory() {
        let result = test_server()
            .await
            .memory_delete(Parameters(DeleteParams { id: -1 }))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        let value: serde_json::Value = serde_toon::from_str(result_text(&result)).unwrap();
        assert_eq!(value, serde_json::json!({"deleted": false, "id": -1}));
    }

    #[tokio::test]
    async fn memory_update_rejects_blank_content_before_opening_store() {
        let result = test_server()
            .await
            .memory_update(Parameters(UpdateParams {
                id: 1,
                content: Some("  ".to_owned()),
                summary: None,
                tags: None,
                context: None,
                confidence: None,
                decay_rate: None,
                memory_type: None,
                attrs: None,
                relations: None,
                refs: None,
            }))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result_text(&result), "content must not be blank");
    }

    #[tokio::test]
    async fn memory_update_rejects_blank_summary_before_opening_store() {
        let result = test_server()
            .await
            .memory_update(Parameters(UpdateParams {
                id: 1,
                content: None,
                summary: Some("  ".to_owned()),
                tags: None,
                context: None,
                confidence: None,
                decay_rate: None,
                memory_type: None,
                attrs: None,
                relations: None,
                refs: None,
            }))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result_text(&result), "summary must not be blank");
    }

    #[tokio::test]
    async fn memory_revalidate_rejects_more_than_one_hundred_ids() {
        let result = test_server()
            .await
            .memory_revalidate(Parameters(RevalidateParams { ids: vec![1; 101] }))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result_text(&result), "too many ids (maximum 100)");
    }

    #[test]
    fn traversal_params_validate_direction_before_opening_store() {
        for direction in ["out", "in", "both"] {
            assert!(
                serde_json::from_value::<TraverseParams>(serde_json::json!({
                    "start_id": 1, "direction": direction,
                }))
                .is_ok()
            );
        }
        assert!(
            serde_json::from_value::<TraverseParams>(serde_json::json!({
                "start_id": 1, "direction": "inn",
            }))
            .is_err()
        );
    }

    #[test]
    fn parse_relations_rejects_nonpositive_target() {
        let error = parse_relations(std::collections::BTreeMap::from([(
            "0".to_owned(),
            "related_to".to_owned(),
        )]))
        .unwrap_err();
        assert!(error.contains("positive numeric id"));
    }
}
