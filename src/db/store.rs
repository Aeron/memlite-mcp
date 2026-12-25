use std::{
    collections::HashSet, fs::OpenOptions, io::ErrorKind, os::unix::fs::OpenOptionsExt, path::Path,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use libsql::{Builder, Connection, Database, OpenFlags, Value};
use tokio::sync::Mutex;

use super::helpers::{
    build_where, clamp_finite, fetch_memory_summaries_by_ids, floats_to_blob,
    parse_compact_memory_row, parse_memory_row, relations_to_json, tags_to_json, unix_secs,
};
use super::hybrid;
#[cfg(test)]
use super::options::InsertOptions;
use super::options::{FilterOptions, ListOrder, SearchCutoffs, UpdateOptions};
use super::types::{
    BatchInsertItem, CompactMemory, GraphStats, HubEntry, Memory, NeighborInfo, Neighbors,
    PathStep, TraverseDirection, TraverseNode, TraverseResult,
};

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
const VECTOR_INDEX_NAME: &str = "memories_embedding_idx";
const NEIGHBOR_LIMIT: usize = 250;
const TRAVERSE_NODE_LIMIT: usize = 250;
const TRAVERSE_EDGE_LIMIT: usize = 500;

/// Checks for a regular database file without following symlinks.
pub(crate) fn database_file_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(anyhow!(
            "refusing database path {}: expected a regular file, not a symlink or special file",
            path.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("checking database path {}", path.display()))
        }
    }
}

async fn validate_relation_targets(tx: &libsql::Transaction, ids: &[i64]) -> Result<()> {
    // Finding missing identifiers with one native JSON table query
    let mut rows = tx
        .query(
            "select coalesce(group_concat(id, ', '), '')
            from (select distinct cast(value as integer) as id
            from json_each(?)
            where not exists (select 1 from memories where rowid = cast(value as integer))
            order by id)",
            libsql::params![serde_json::to_string(ids)?],
        )
        .await?;
    let missing: String = rows
        .next()
        .await?
        .expect("aggregate query returns one row")
        .get(0)?;
    match missing.as_str() {
        "" => Ok(()),
        ids => Err(anyhow!(
            "relations reference missing memory identifiers: {ids}"
        )),
    }
}

/// Provides persistent memory operations over explicit query and mutation connections.
pub struct MemoryStore {
    db: Database,
    read_conn: Connection,
    write_conn: Mutex<Connection>,
}

impl MemoryStore {
    /// Opens (or creates) a local SQLite DB at `path`.
    pub async fn open(path: &Path, model_name: &str, embedding_dimensions: usize) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::config::create_private_dir_all(parent)?;
        }

        // Rejecting redirected sidecars before SQLite can open or recover them
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            database_file_exists(Path::new(&sidecar))?;
        }

        // Reserving new files privately so SQLite journals inherit owner-only access
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => (),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                database_file_exists(path)?;
            }
            Err(error) => return Err(error.into()),
        }
        let db = Builder::new_local(path)
            .flags(OpenFlags::SQLITE_OPEN_READ_WRITE)
            .build()
            .await?;
        let write_conn = db.connect()?;
        write_conn.busy_timeout(BUSY_TIMEOUT)?;

        // Validating before persistent pragmas without reserving the writer on current databases
        let needs_migration = super::migrations::needs_migration(&write_conn, model_name).await?;
        write_conn.query("pragma journal_mode = wal", ()).await?;
        write_conn
            .execute("pragma synchronous = normal", ())
            .await?;
        if needs_migration {
            super::migrations::run(&write_conn, model_name, embedding_dimensions).await?;
        }

        let read_conn = db.connect()?;
        read_conn.busy_timeout(BUSY_TIMEOUT)?;

        Ok(MemoryStore {
            db,
            read_conn,
            write_conn: Mutex::new(write_conn),
        })
    }

    /// Opens an isolated deferred transaction for multi-query reads.
    async fn read_transaction(&self) -> Result<libsql::Transaction> {
        let conn = self.db.connect()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(conn
            .transaction_with_behavior(libsql::TransactionBehavior::Deferred)
            .await?)
    }

    /// Inserts a new memory and returns its rowid.
    ///
    /// `confidence` defaults to 1.0 and `decay_rate` defaults to 0.0 when None.
    /// Non-finite values are rejected; finite values are clamped to [0.0, 1.0].
    #[cfg(test)]
    pub async fn insert(
        &self,
        content: &str,
        embedding: &[f32],
        opts: InsertOptions<'_>,
    ) -> Result<i64> {
        let item = BatchInsertItem {
            content: content.to_owned(),
            embedding: embedding.to_vec(),
            summary: opts.summary.to_owned(),
            tags: opts.tags.to_vec(),
            context: opts.context.map(str::to_owned),
            confidence: opts.confidence.unwrap_or(1.0),
            decay_rate: opts.decay_rate.unwrap_or(0.0),
            memory_type: opts.memory_type,
            attrs: opts.attrs.unwrap_or_default(),
            relations: opts.relations.to_vec(),
            refs: opts.refs.to_vec(),
        };
        self.insert_batch(vec![item])
            .await?
            .pop()
            .ok_or_else(|| anyhow!("single-item insert returned no identifier"))
    }

    /// Inserts multiple memories in a single transaction, returning their rowids in input order.
    ///
    /// All rows are inserted atomically: if any insert fails the transaction is rolled back
    /// and no rows are written. Non-finite `confidence` and `decay_rate` values are rejected;
    /// finite values are clamped to [0.0, 1.0].
    pub async fn insert_batch(&self, mut items: Vec<BatchInsertItem>) -> Result<Vec<i64>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        // Validating and clamping every item before starting any writes
        for item in &mut items {
            if item.summary.trim().is_empty() {
                return Err(anyhow!("summary must not be blank"));
            }
            item.confidence = clamp_finite(item.confidence, "confidence")?;
            item.decay_rate = clamp_finite(item.decay_rate, "decay_rate")?;
        }

        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let relation_ids: Vec<i64> = items
            .iter()
            .flat_map(|item| item.relations.iter().map(|(id, _)| *id))
            .collect();
        validate_relation_targets(&tx, &relation_ids).await?;

        let now = unix_secs();
        let sql = "insert into memories (
                content, summary, tags, embedding, created_at, updated_at, context,
                confidence, decay_rate, last_seen_at, type, relations, refs, attrs
            ) values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
        let mut ids = Vec::with_capacity(items.len());

        for item in items {
            let tags_json = tags_to_json(&item.tags)?;
            let relations_json = relations_to_json(&item.relations)?;
            let item_refs_json = serde_json::to_string(&item.refs)?;
            let item_attrs_json = serde_json::to_string(&item.attrs)?;
            let emb_blob = floats_to_blob(&item.embedding);

            tx.execute(
                sql,
                libsql::params_from_iter([
                    Value::Text(item.content),
                    Value::Text(item.summary),
                    Value::Text(tags_json.clone()),
                    Value::Blob(emb_blob),
                    Value::Integer(now),
                    Value::Integer(now),
                    item.context.map(Value::Text).unwrap_or(Value::Null),
                    Value::Real(item.confidence),
                    Value::Real(item.decay_rate),
                    Value::Integer(now),
                    Value::Text(item.memory_type.to_string()),
                    Value::Text(relations_json.clone()),
                    Value::Text(item_refs_json),
                    Value::Text(item_attrs_json),
                ]),
            )
            .await?;

            let id = tx.last_insert_rowid();
            ids.push(id);

            // Populating normalized tables from the same canonical JSON values
            tx.execute(
                "insert or ignore into memory_tags (memory_id, tag)
                 select ?, value from json_each(?) where trim(value) != ''",
                libsql::params![id, tags_json],
            )
            .await?;
            tx.execute(
                "insert or ignore into memory_relations (from_id, to_id, kind)
                 select ?, cast(key as integer), value from json_each(?)",
                libsql::params![id, relations_json],
            )
            .await?;
        }

        tx.commit().await?;

        Ok(ids)
    }

    /// Fuses bounded cosine and trigram candidate ranks on one read snapshot.
    ///
    /// Applies the same metadata filters and score cutoffs to both candidate pools.
    pub async fn search(
        &self,
        query_text: &str,
        query_embedding: &[f32],
        filter: FilterOptions<'_>,
        limit: u32,
        cutoffs: SearchCutoffs,
    ) -> Result<Vec<(Memory, f64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        const SELECT_RESULT: &str = "select
            m.rowid, cast(m.content as blob), cast(m.summary as blob), m.tags,
            m.created_at, m.updated_at, cast(m.context as blob),
            m.confidence, m.decay_rate, m.last_seen_at, m.type,
            m.relations, m.refs, m.attrs,
            vector_distance_cos(m.embedding, ?1) as dist";

        let limit = limit as usize;
        let mut params = vec![Value::Blob(floats_to_blob(query_embedding))];
        let where_sql = build_where(&filter, &mut params)?;
        let conn = self.read_transaction().await?;
        let candidate_limit = limit.saturating_mul(4).min(400);

        // Retrieving the cosine pool before admitting additional lexical candidates
        let mut vector_params = params.clone();
        vector_params.push(Value::Integer(candidate_limit as i64));
        let sql = if where_sql.is_empty() {
            format!(
                "{SELECT_RESULT}
                 from vector_top_k('{VECTOR_INDEX_NAME}', ?1, ?2) as v
                 join memories m on m.rowid = v.id
                 order by dist asc, m.rowid asc"
            )
        } else {
            format!(
                "{SELECT_RESULT} from memories m {where_sql} order by dist asc, m.rowid asc limit ?"
            )
        };
        let (mut candidates, scanned) =
            Self::read_search_results(&conn, &sql, vector_params, &cutoffs).await?;
        let vector_count = candidates.len();
        let units = hybrid::lexicon(&conn, query_text, candidate_limit).await?;

        // Skipping another metadata scan when exact cosine already covered all eligible rows
        if !units.is_empty() && (where_sql.is_empty() || scanned == candidate_limit) {
            let mut seen: HashSet<_> = candidates.iter().map(|(memory, _)| memory.id).collect();
            let ids: Vec<_> = units
                .iter()
                .flat_map(|unit| unit.ids.iter().copied())
                .filter(|id| seen.insert(*id))
                .take(candidate_limit)
                .collect();
            if !ids.is_empty() {
                let conjunction = if where_sql.is_empty() { "where" } else { "and" };
                params.push(Value::Text(serde_json::to_string(&ids)?));
                let sql = format!(
                    "{SELECT_RESULT} from memories m {where_sql}
                     {conjunction} m.rowid in (select value from json_each(?)) and m.embedding is not null
                     order by dist asc, m.rowid asc"
                );
                candidates.extend(
                    Self::read_search_results(&conn, &sql, params, &cutoffs)
                        .await?
                        .0,
                );
            }
        }
        Ok(hybrid::rank(candidates, vector_count, &units, limit))
    }

    /// Reads distance-sorted candidates and counts rows within the distance cutoff.
    async fn read_search_results(
        conn: &Connection,
        sql: &str,
        params: Vec<Value>,
        cutoffs: &SearchCutoffs,
    ) -> Result<(Vec<(Memory, f64)>, usize)> {
        let mut rows = conn.query(sql, libsql::params_from_iter(params)).await?;

        let mut results = Vec::new();
        let mut scanned = 0;
        while let Some(row) = rows.next().await? {
            let dist: f64 = row.get(14)?;
            if cutoffs.max_distance.is_some_and(|max| dist > max) {
                break;
            }
            scanned += 1;
            let memory = parse_memory_row(&row)?;
            if cutoffs
                .min_confidence
                .is_none_or(|min| memory.effective_confidence() >= min)
            {
                results.push((memory, dist));
            }
        }
        Ok((results, scanned))
    }

    /// Returns memories ordered by the selected timestamp, newest first.
    ///
    /// Optionally pre-filters by identifiers, tags, type, attrs, or refs.
    pub async fn list(
        &self,
        filter: FilterOptions<'_>,
        limit: u32,
        offset: u32,
        order: ListOrder,
    ) -> Result<Vec<Memory>> {
        let mut params: Vec<Value> = Vec::new();
        let where_sql = build_where(&filter, &mut params)?;
        let order_column = order.column();
        params.push(Value::Integer(limit as i64));
        params.push(Value::Integer(offset as i64));

        let sql = format!(
            "select
                rowid, cast(content as blob), cast(summary as blob), tags,
                created_at, updated_at, cast(context as blob),
                confidence, decay_rate, last_seen_at, type, relations, refs, attrs
            from memories
            {where_sql}
            order by {order_column} desc, rowid desc
            limit ? offset ?"
        );
        let mut rows = self
            .read_conn
            .query(&sql, libsql::params_from_iter(params))
            .await?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(parse_memory_row(&row)?);
        }

        Ok(results)
    }

    /// Returns memories without loading full content or context fields.
    pub async fn list_compact(
        &self,
        filter: FilterOptions<'_>,
        limit: u32,
        offset: u32,
        order: ListOrder,
    ) -> Result<Vec<CompactMemory>> {
        let mut params: Vec<Value> = Vec::new();
        let where_sql = build_where(&filter, &mut params)?;
        let order_column = order.column();
        params.push(Value::Integer(limit as i64));
        params.push(Value::Integer(offset as i64));

        let sql = format!(
            "select
                rowid, cast(summary as blob), tags, created_at, updated_at,
                confidence, decay_rate, last_seen_at, type, relations, refs, attrs
            from memories
            {where_sql}
            order by {order_column} desc, rowid desc
            limit ? offset ?"
        );
        let mut rows = self
            .read_conn
            .query(&sql, libsql::params_from_iter(params))
            .await?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(parse_compact_memory_row(&row)?);
        }

        Ok(results)
    }

    /// Returns all distinct tags with occurrence counts, ordered by count descending.
    ///
    /// Reads from the normalized `memory_tags` table (indexed).
    pub async fn tags(&self) -> Result<Vec<(String, u32)>> {
        let mut rows = self
            .read_conn
            .query(
                "select tag, count(*) as cnt
                from memory_tags
                group by tag
                order by cnt desc",
                (),
            )
            .await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            let tag: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            results.push((tag, count as u32));
        }
        Ok(results)
    }

    /// Returns whether a memory with the given row identifier exists.
    pub async fn contains(&self, id: i64) -> Result<bool> {
        let mut rows = self
            .read_conn
            .query(
                "select 1 from memories where rowid = ? limit 1",
                libsql::params![id],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Deletes a memory by rowid; returns true if a row was actually removed.
    pub async fn delete(&self, id: i64) -> Result<bool> {
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let affected = tx
            .execute("delete from memories where rowid = ?", libsql::params![id])
            .await?;

        // Cleaning up auxiliary rows for the deleted memory
        if affected > 0 {
            tx.execute(
                "delete from memory_tags where memory_id = ?",
                libsql::params![id],
            )
            .await?;

            // Removing incoming links from source JSON before deleting normalized edges
            let relation_path = format!("$.\"{id}\"");
            tx.execute(
                "update memories
                 set relations = json_remove(relations, ?), updated_at = ?
                 where rowid in (
                    select from_id from memory_relations where to_id = ?
                 )",
                libsql::params![relation_path, unix_secs(), id],
            )
            .await?;
            tx.execute(
                "delete from memory_relations where from_id = ? or to_id = ?",
                libsql::params![id, id],
            )
            .await?;
        }

        tx.commit().await?;

        Ok(affected > 0)
    }

    /// Updates the specified fields of a memory row.
    ///
    /// - Blank `summary` values are rejected.
    /// - `context = Some("")` clears the context (sets to NULL).
    /// - `attrs = Some({})` clears all type-specific extra fields.
    /// - Replacement `content` requires a new `embedding` to keep the index consistent.
    /// - Non-finite `confidence` and `decay_rate` values are rejected;
    ///   finite values are clamped to [0.0, 1.0] when provided.
    /// - `last_seen_at` is always bumped to now when any field is updated,
    ///   resetting the confidence decay clock.
    /// - Returns true when at least one row was modified.
    pub async fn update(&self, id: i64, opts: UpdateOptions<'_>) -> Result<bool> {
        let UpdateOptions {
            content,
            summary,
            tags,
            embedding,
            context,
            confidence,
            decay_rate,
            memory_type,
            attrs,
            relations,
            refs,
        } = opts;
        if content.is_some() && embedding.is_none() {
            return Err(anyhow!("replacement content requires an embedding"));
        }
        if summary.is_some_and(|value| value.trim().is_empty()) {
            return Err(anyhow!("summary must not be blank"));
        }
        let confidence = confidence
            .map(|value| clamp_finite(value, "confidence"))
            .transpose()?;
        let decay_rate = decay_rate
            .map(|value| clamp_finite(value, "decay_rate"))
            .transpose()?;
        if content.is_none()
            && summary.is_none()
            && tags.is_none()
            && embedding.is_none()
            && context.is_none()
            && confidence.is_none()
            && decay_rate.is_none()
            && memory_type.is_none()
            && attrs.is_none()
            && relations.is_none()
            && refs.is_none()
        {
            return Ok(false);
        }

        let tags_json = tags.map(tags_to_json).transpose()?;
        let relations_json = relations.map(relations_to_json).transpose()?;
        let conn = self.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        if let Some(updated_relations) = relations {
            let relation_ids: Vec<i64> = updated_relations
                .iter()
                .map(|(target_id, _)| *target_id)
                .collect();
            validate_relation_targets(&tx, &relation_ids).await?;
        }
        let now = unix_secs();

        // Building SET clauses and positional params for each provided field
        let mut set_clauses: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();

        if let Some(c) = content {
            set_clauses.push("content = ?");
            params.push(Value::Text(c.to_owned()));
        }
        if let Some(s) = summary {
            set_clauses.push("summary = ?");
            params.push(Value::Text(s.to_owned()));
        }
        if let Some(value) = &tags_json {
            set_clauses.push("tags = ?");
            params.push(Value::Text(value.clone()));
        }
        if let Some(emb) = embedding {
            set_clauses.push("embedding = ?");
            params.push(Value::Blob(floats_to_blob(emb)));
        }
        if let Some(ctx) = context {
            set_clauses.push("context = ?");
            params.push(if ctx.is_empty() {
                Value::Null
            } else {
                Value::Text(ctx.to_owned())
            });
        }
        if let Some(c) = confidence {
            set_clauses.push("confidence = ?");
            params.push(Value::Real(c));
        }
        if let Some(dr) = decay_rate {
            set_clauses.push("decay_rate = ?");
            params.push(Value::Real(dr));
        }
        if let Some(mt) = memory_type {
            set_clauses.push("type = ?");
            params.push(Value::Text(mt.to_string()));
        }
        if let Some(a) = &attrs {
            set_clauses.push("attrs = ?");
            params.push(Value::Text(serde_json::to_string(a)?));
        }
        if let Some(value) = &relations_json {
            set_clauses.push("relations = ?");
            params.push(Value::Text(value.clone()));
        }
        if let Some(r) = refs {
            set_clauses.push("refs = ?");
            params.push(Value::Text(serde_json::to_string(r)?));
        }
        // Always bump both timestamps: updated_at records the data change,
        // last_seen_at resets the confidence decay clock
        set_clauses.push("updated_at = ?");
        params.push(Value::Integer(now));
        set_clauses.push("last_seen_at = ?");
        params.push(Value::Integer(now));
        params.push(Value::Integer(id));
        let sql = format!(
            "update memories set {} where rowid = ?",
            set_clauses.join(", ")
        );

        let affected = tx.execute(&sql, libsql::params_from_iter(params)).await?;

        // Synchronizing normalized tables from the same canonical JSON values
        if affected > 0
            && let Some(value) = tags_json
        {
            tx.execute(
                "delete from memory_tags where memory_id = ?",
                libsql::params![id],
            )
            .await?;
            tx.execute(
                "insert or ignore into memory_tags (memory_id, tag)
                 select ?, value from json_each(?) where trim(value) != ''",
                libsql::params![id, value],
            )
            .await?;
        }

        if affected > 0
            && let Some(value) = relations_json
        {
            tx.execute(
                "delete from memory_relations where from_id = ?",
                libsql::params![id],
            )
            .await?;
            tx.execute(
                "insert or ignore into memory_relations (from_id, to_id, kind)
                 select ?, cast(key as integer), value from json_each(?)",
                libsql::params![id, value],
            )
            .await?;
        }

        tx.commit().await?;

        Ok(affected > 0)
    }

    /// Resets the decay clock on a batch of memories without changing any other field.
    ///
    /// Issues a single update touching only `last_seen_at`. Returns the count of rows
    /// actually modified; may be less than `ids.len()` when some identifiers do not exist.
    pub async fn revalidate_batch(&self, ids: &[i64]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.write_conn.lock().await;
        let now = unix_secs();
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!("update memories set last_seen_at = ? where rowid in ({placeholders})");
        let mut params: Vec<Value> = Vec::with_capacity(1 + ids.len());
        params.push(Value::Integer(now));
        for id in ids {
            params.push(Value::Integer(*id));
        }
        let affected = conn.execute(&sql, libsql::params_from_iter(params)).await?;
        Ok(affected)
    }

    /// Returns up to 250 immediate neighbors in each direction after applying the kind filter.
    pub async fn neighbors(&self, id: i64, kind_filter: Option<&str>) -> Result<Neighbors> {
        let tx = self.read_transaction().await?;
        let read_pairs = async |anchor, other| -> Result<_> {
            let sql = format!(
                "select {other}, kind from memory_relations
                 where {anchor} = ?1 and (?2 is null or kind = ?2)
                 order by kind, {other} limit ?3"
            );
            let mut rows = tx
                .query(
                    &sql,
                    libsql::params![id, kind_filter, NEIGHBOR_LIMIT as i64 + 1],
                )
                .await?;
            let mut pairs: Vec<(i64, String)> = Vec::new();
            while let Some(row) = rows.next().await? {
                if pairs.len() == NEIGHBOR_LIMIT {
                    return Ok((pairs, true));
                }
                pairs.push((row.get(0)?, row.get(1)?));
            }
            Ok((pairs, false))
        };
        let (outgoing, outgoing_truncated) = read_pairs("from_id", "to_id").await?;
        let (incoming, incoming_truncated) = read_pairs("to_id", "from_id").await?;

        // Fetching compact summaries only for the rows being returned
        let unique_other_ids: HashSet<_> = outgoing
            .iter()
            .chain(&incoming)
            .map(|(id, _)| *id)
            .collect();
        let all_other_ids: Vec<_> = unique_other_ids.into_iter().collect();
        let memory_map = fetch_memory_summaries_by_ids(&tx, &all_other_ids).await?;
        let hydrate = |pairs: Vec<(i64, String)>| {
            pairs
                .into_iter()
                .map(|(other_id, kind)| NeighborInfo {
                    memory: memory_map.get(&other_id).cloned(),
                    other_id,
                    kind,
                })
                .collect()
        };

        Ok(Neighbors {
            outgoing: hydrate(outgoing),
            incoming: hydrate(incoming),
            outgoing_truncated,
            incoming_truncated,
        })
    }

    /// Runs a BFS from `start_id`, following edges up to `max_depth` hops.
    ///
    /// `direction` controls which edges are followed: outgoing, incoming, or both.
    /// `kind_filter` restricts traversal to edges with that exact kind label.
    /// Depth is capped at 5. The result holds up to 250 nodes and 500 edges.
    pub async fn traverse(
        &self,
        start_id: i64,
        max_depth: u32,
        kind_filter: Option<&str>,
        direction: TraverseDirection,
    ) -> Result<TraverseResult> {
        let tx = self.read_transaction().await?;
        let conn = &tx;
        let max_depth = max_depth.min(5);

        let mut visited = std::collections::HashMap::from([(start_id, (0, None))]);
        let mut edges = HashSet::new();
        let mut frontier = vec![start_id];
        let mut truncated = false;

        'bfs: for depth in 1..=max_depth {
            if frontier.is_empty() {
                break;
            }
            let frontier_json = serde_json::to_string(&frontier)?;
            let mut next_frontier = Vec::new();

            // Considering outgoing edges first within each layer, then incoming edges
            for outgoing in [true, false] {
                let (anchor, other) = match (outgoing, direction) {
                    (true, TraverseDirection::Out | TraverseDirection::Both) => {
                        ("from_id", "to_id")
                    }
                    (false, TraverseDirection::In | TraverseDirection::Both) => {
                        ("to_id", "from_id")
                    }
                    _ => continue,
                };
                let sql = format!(
                    "select from_id, to_id, kind from memory_relations
                     where {anchor} in (select value from json_each(?1))
                       and (?2 is null or kind = ?2)
                     order by {anchor}, {other}, kind"
                );
                let mut rows = conn
                    .query(&sql, libsql::params![frontier_json.as_str(), kind_filter])
                    .await?;
                while let Some(row) = rows.next().await? {
                    let edge = (
                        row.get::<i64>(0)?,
                        row.get::<i64>(1)?,
                        row.get::<String>(2)?,
                    );
                    if edges.contains(&edge) {
                        continue;
                    }
                    let neighbor = if outgoing { edge.1 } else { edge.0 };
                    let discover = !visited.contains_key(&neighbor);
                    if edges.len() == TRAVERSE_EDGE_LIMIT
                        || (discover && visited.len() == TRAVERSE_NODE_LIMIT)
                    {
                        truncated = true;
                        break 'bfs;
                    }
                    if discover {
                        visited.insert(neighbor, (depth, Some(edge.2.clone())));
                        next_frontier.push(neighbor);
                    }
                    edges.insert(edge);
                }
            }
            frontier = next_frontier;
        }

        // Fetching compact summaries for all discovered nodes
        let all_ids: Vec<i64> = visited.keys().copied().collect();
        let mut memory_map = fetch_memory_summaries_by_ids(conn, &all_ids).await?;

        let mut nodes: Vec<TraverseNode> = visited
            .into_iter()
            .filter_map(|(nid, (depth, via_kind))| {
                memory_map.remove(&nid).map(|memory| TraverseNode {
                    memory,
                    depth,
                    via_kind,
                })
            })
            .collect();
        nodes.sort_by_key(|n| (n.depth, n.memory.id));

        let mut edge_vec: Vec<(i64, i64, String)> = edges.into_iter().collect();
        edge_vec.sort();

        Ok(TraverseResult {
            start_id,
            nodes,
            edges: edge_vec,
            truncated,
        })
    }

    /// Finds the shortest directed path from `from_id` to `to_id` via outgoing edges.
    ///
    /// Returns None when no path exists within `max_hops` (capped at 10).
    /// The returned vec starts with the source memory (via_kind = None) and ends
    /// with the destination, each step carrying the relation kind used to arrive.
    /// At each hop, edges are considered in source, destination, and kind order.
    pub async fn path(
        &self,
        from_id: i64,
        to_id: i64,
        max_hops: u32,
    ) -> Result<Option<Vec<PathStep>>> {
        if from_id == to_id {
            let mut map = fetch_memory_summaries_by_ids(&self.read_conn, &[from_id]).await?;
            return Ok(map.remove(&from_id).map(|memory| {
                vec![PathStep {
                    memory,
                    via_kind: None,
                }]
            }));
        }

        let tx = self.read_transaction().await?;
        let conn = &tx;
        let max_hops = max_hops.min(10);

        // BFS with parent tracking: child_id -> (parent_id, edge_kind)
        let mut parent: std::collections::HashMap<i64, (i64, String)> =
            std::collections::HashMap::new();
        let mut visited: std::collections::HashSet<i64> = std::collections::HashSet::new();
        visited.insert(from_id);
        let mut frontier: Vec<i64> = vec![from_id];
        let mut found = false;

        'bfs: for _ in 0..max_hops {
            if frontier.is_empty() {
                break;
            }
            // Keeping wide frontiers within SQLite's bind limit and breaking ties consistently
            let mut rows = conn
                .query(
                    "select from_id, to_id, kind from memory_relations
                     where from_id in (select value from json_each(?))
                     order by from_id, to_id, kind",
                    libsql::params![serde_json::to_string(&frontier)?],
                )
                .await?;
            let mut next_frontier: Vec<i64> = Vec::new();
            while let Some(row) = rows.next().await? {
                let f: i64 = row.get(0)?;
                let t: i64 = row.get(1)?;
                let kind: String = row.get(2)?;
                if !visited.contains(&t) {
                    visited.insert(t);
                    parent.insert(t, (f, kind));
                    if t == to_id {
                        found = true;
                        break 'bfs;
                    }
                    next_frontier.push(t);
                }
            }
            frontier = next_frontier;
        }

        if !found {
            return Ok(None);
        }

        // Reconstructing the path by consuming parent links back to from_id
        let mut path_ids: Vec<(i64, Option<String>)> = Vec::new();
        let mut current = to_id;
        loop {
            if current == from_id {
                path_ids.push((from_id, None));
                break;
            }
            let (previous, kind) = parent.remove(&current).ok_or_else(|| {
                anyhow!("path has no predecessor for memory identifier: {current}")
            })?;
            path_ids.push((current, Some(kind)));
            current = previous;
        }
        path_ids.reverse();

        // Fetching compact summaries for all path nodes
        let ids: Vec<i64> = path_ids.iter().map(|(id, _)| *id).collect();
        let mut memory_map = fetch_memory_summaries_by_ids(conn, &ids).await?;

        let steps = path_ids
            .into_iter()
            .map(|(id, via_kind)| {
                let memory = memory_map
                    .remove(&id)
                    .ok_or_else(|| anyhow!("path references missing memory identifier: {id}"))?;
                Ok(PathStep { memory, via_kind })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Some(steps))
    }

    /// Returns the top-N most-connected memories by total degree (out + in).
    ///
    /// Degree is computed globally across all agents. Memories without any relations
    /// are not included. The result is ordered by total degree descending.
    pub async fn hubs(&self, top_n: u32) -> Result<Vec<HubEntry>> {
        let top_n = top_n.min(50) as i64;

        // Using a CTE to union out-degree and in-degree aggregates, then join with memories
        let sql = "
            with out_deg as (
                select from_id as id, count(*) as cnt
                from memory_relations
                group by from_id
            ),
            in_deg as (
                select to_id as id, count(*) as cnt
                from memory_relations
                group by to_id
            ),
            all_ids as (
                select id from out_deg
                union
                select id from in_deg
            )
            select
                a.id,
                coalesce(o.cnt, 0) as out_degree,
                coalesce(i.cnt, 0) as in_degree,
                cast(m.summary as blob),
                m.type
            from all_ids a
            left join out_deg o on o.id = a.id
            left join in_deg i on i.id = a.id
            join memories m on m.rowid = a.id
            order by (coalesce(o.cnt, 0) + coalesce(i.cnt, 0)) desc, a.id asc
            limit ?
        ";

        let mut rows = self.read_conn.query(sql, libsql::params![top_n]).await?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next().await? {
            let id: i64 = row.get(0)?;
            let out_degree: i64 = row.get(1)?;
            let in_degree: i64 = row.get(2)?;
            let summary = String::from_utf8(row.get(3)?)?;
            let memory_type = match row.get_value(4)? {
                Value::Null => None,
                Value::Text(s) => s.parse().ok(),
                _ => None,
            };
            entries.push(HubEntry {
                id,
                summary,
                memory_type,
                out_degree: out_degree as u32,
                in_degree: in_degree as u32,
            });
        }
        Ok(entries)
    }

    /// Returns graph-level statistics: memory counts, relation totals, and relation kinds.
    ///
    /// All counts are global across agents, matching the rest of the graph subsystem
    /// (`neighbors`, `traverse`, `path`, `hubs`): the relation graph is a single shared
    /// structure with no agent column, and edges may legitimately cross agent boundaries.
    pub async fn graph_stats(&self) -> Result<GraphStats> {
        let tx = self.read_transaction().await?;
        let conn = &tx;

        // Total memories
        let mut rows = conn.query("select count(*) from memories", ()).await?;
        let total_memories = rows
            .next()
            .await?
            .map(|r| r.get::<i64>(0).unwrap_or(0) as u64)
            .unwrap_or(0);

        // Memories by type
        let mut rows = conn
            .query(
                "select type, count(*) from memories group by type order by count(*) desc",
                (),
            )
            .await?;
        let mut by_type: Vec<(Option<String>, u64)> = Vec::new();
        while let Some(row) = rows.next().await? {
            let type_name = match row.get_value(0)? {
                Value::Null => None,
                Value::Text(s) => Some(s),
                _ => None,
            };
            let cnt: i64 = row.get(1)?;
            by_type.push((type_name, cnt as u64));
        }

        // Total relation edges (always global)
        let mut rows = conn
            .query("select count(*) from memory_relations", ())
            .await?;
        let total_relations = rows
            .next()
            .await?
            .map(|r| r.get::<i64>(0).unwrap_or(0) as u64)
            .unwrap_or(0);

        // Distinct relation kinds
        let mut rows = conn
            .query(
                "select distinct kind from memory_relations order by kind",
                (),
            )
            .await?;
        let mut relation_kinds: Vec<String> = Vec::new();
        while let Some(row) = rows.next().await? {
            relation_kinds.push(row.get(0)?);
        }

        Ok(GraphStats {
            total_memories,
            by_type,
            total_relations,
            relation_kinds,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::NamedTempFile;

    use super::*;
    use crate::db::{MemoryAttrSeverity, MemoryAttrs, MemoryStatus, MemoryType};

    async fn fresh() -> (MemoryStore, NamedTempFile) {
        let tmp = NamedTempFile::new().unwrap();
        let store = MemoryStore::open(tmp.path(), "test-model", 2)
            .await
            .unwrap();
        (store, tmp)
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[tokio::test]
    async fn open_creates_private_database_and_sidecars() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("new/data/memory.db");
        let _store = MemoryStore::open(&path, "test-model", 2).await.unwrap();

        assert_eq!(mode(root.path()), 0o755);
        assert_eq!(mode(&root.path().join("new")), 0o700);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        for file in [
            path.clone(),
            path.with_extension("db-wal"),
            path.with_extension("db-shm"),
        ] {
            assert_eq!(mode(&file), 0o600, "{}", file.display());
        }
    }

    #[tokio::test]
    async fn open_preserves_existing_file_and_directory_permissions() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = root.path().join("memory.db");
        std::fs::write(&path, []).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let store = MemoryStore::open(&path, "test-model", 2).await.unwrap();
        let _second = MemoryStore::open(&path, "test-model", 2).await.unwrap();

        assert_eq!(mode(root.path()), 0o755);
        for file in [
            path.clone(),
            path.with_extension("db-wal"),
            path.with_extension("db-shm"),
        ] {
            assert_eq!(mode(&file), 0o640, "{}", file.display());
        }
        drop(store);
    }

    #[tokio::test]
    async fn open_preserves_existing_sidecar_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("memory.db");
        let _store = MemoryStore::open(&path, "test-model", 2).await.unwrap();
        for extension in ["db-wal", "db-shm"] {
            std::fs::set_permissions(
                path.with_extension(extension),
                std::fs::Permissions::from_mode(0o640),
            )
            .unwrap();
        }
        let _second = MemoryStore::open(&path, "test-model", 2).await.unwrap();

        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&path.with_extension("db-wal")), 0o640);
        assert_eq!(mode(&path.with_extension("db-shm")), 0o640);
    }

    #[tokio::test]
    async fn open_rejects_database_symlinks_without_changing_targets() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::write(&target, b"untouched").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path = root.path().join("memory.db");
        symlink(&target, &path).unwrap();

        let error = MemoryStore::open(&path, "test-model", 2)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("expected a regular file"));
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert_eq!(mode(&target), 0o644);
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());

        std::fs::remove_file(&target).unwrap();
        assert!(MemoryStore::open(&path, "test-model", 2).await.is_err());
        assert!(!target.exists());
        assert!(std::fs::symlink_metadata(path).unwrap().is_symlink());
    }

    #[tokio::test]
    async fn open_rejects_sidecar_symlinks_before_creating_database() {
        for extension in ["db-wal", "db-shm", "db-journal"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("memory.db");
            let target = root.path().join("target");
            std::fs::write(&target, b"untouched").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
            let sidecar = path.with_extension(extension);
            symlink(&target, &sidecar).unwrap();

            let error = MemoryStore::open(&path, "test-model", 2)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains("expected a regular file"));
            assert!(!path.exists());
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
            assert_eq!(mode(&target), 0o644);
            assert!(std::fs::symlink_metadata(&sidecar).unwrap().is_symlink());

            std::fs::remove_file(&target).unwrap();
            assert!(MemoryStore::open(&path, "test-model", 2).await.is_err());
            assert!(!target.exists());
            assert!(!path.exists());
            assert!(std::fs::symlink_metadata(sidecar).unwrap().is_symlink());
        }
    }

    #[tokio::test]
    async fn open_rejects_non_regular_database_paths() {
        let root = tempfile::tempdir().unwrap();
        let error = MemoryStore::open(root.path(), "test-model", 2)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("expected a regular file"));
    }

    #[tokio::test]
    async fn read_connection_excludes_uncommitted_writes() {
        let (store, _tmp) = fresh().await;
        let conn = store.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await
            .unwrap();
        tx.execute(
            "insert into meta (key, value) values (?, ?)",
            libsql::params!["test", "pending"],
        )
        .await
        .unwrap();

        let mut rows = store
            .read_conn
            .query("select value from meta where key = 'test'", ())
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_none());
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn cold_reader_opens_while_a_write_is_pending() {
        let (store, file) = fresh().await;
        let conn = store.write_conn.lock().await;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await
            .unwrap();
        let insert = "insert into memories (content, summary, created_at, updated_at) values ('content', 'summary', 1, 1)";
        tx.execute(insert, ()).await.unwrap();

        // Running on a separate thread so SQLite's busy wait cannot stall the test deadline
        let path = file.path().to_owned();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    MemoryStore::open(&path, "test-model", 2)
                        .await?
                        .graph_stats()
                        .await
                });
            send.send(result).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(2));
        tx.rollback().await.unwrap();
        reader.join().unwrap();
        assert_eq!(
            result
                .expect("cold reader waited for writer")
                .unwrap()
                .total_memories,
            0
        );
    }

    // 2-D unit vectors used throughout: cheap, no model download needed
    const V1: [f32; 2] = [1.0, 0.0];
    const V2: [f32; 2] = [0.0, 1.0];

    #[tokio::test]
    async fn insert_returns_positive_id() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("hello", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(id > 0);
    }

    #[tokio::test]
    async fn list_empty_store() {
        let (store, _tmp) = fresh().await;
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn insert_and_list_roundtrip() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "content",
                &V1,
                InsertOptions {
                    summary: "summary\0suffix",
                    tags: &["tag".into()],
                    context: Some("why\0detail"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let m = &rows[0];
        assert_eq!(m.id, id);
        assert_eq!(m.content, "content");
        assert_eq!(m.summary, "summary\0suffix");
        assert_eq!(m.tags, ["tag"]);
        assert_eq!(m.context.as_deref(), Some("why\0detail"));
        let search = store
            .search(
                "content",
                &V1,
                FilterOptions::default(),
                10,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(search[0].0.summary, m.summary);
        assert_eq!(search[0].0.context, m.context);
        // Defaults
        assert_eq!(m.confidence, 1.0);
        assert_eq!(m.decay_rate, 0.0);
        assert!(m.last_seen_at > 0);
    }

    #[tokio::test]
    async fn compact_list_roundtrips_metadata_without_full_prose() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "large content that compact reads do not select",
                &V1,
                InsertOptions {
                    summary: "compact\0summary",
                    tags: &["compact".into()],
                    context: Some("large context that compact reads do not select"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let rows = store
            .list_compact(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].summary, "compact\0summary");
        assert_eq!(rows[0].tags, ["compact"]);
    }

    #[tokio::test]
    async fn insert_stores_confidence_and_decay_rate() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    confidence: Some(0.7),
                    decay_rate: Some(0.01),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].confidence, 0.7);
        assert_eq!(rows[0].decay_rate, 0.01);
    }

    #[tokio::test]
    async fn list_paginates_without_overlap() {
        let (store, _tmp) = fresh().await;
        for i in 0..5 {
            store
                .insert(&format!("item {i}"), &V1, InsertOptions::default())
                .await
                .unwrap();
        }
        let page0 = store
            .list(FilterOptions::default(), 3, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        let page1 = store
            .list(FilterOptions::default(), 3, 3, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(page0.len(), 3);
        assert_eq!(page1.len(), 2);
        let ids0: Vec<i64> = page0.iter().map(|m| m.id).collect();
        let ids1: Vec<i64> = page1.iter().map(|m| m.id).collect();
        assert!(ids0.iter().all(|id| !ids1.contains(id)));
    }

    #[tokio::test]
    async fn list_filters_by_ids() {
        let (store, _tmp) = fresh().await;
        let tagged_id = store
            .insert(
                "tagged",
                &V1,
                InsertOptions {
                    tags: &["bug".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let other_id = store
            .insert("other", &V1, InsertOptions::default())
            .await
            .unwrap();

        let exact = store
            .list(
                FilterOptions {
                    ids: Some(&[tagged_id, 999]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].id, tagged_id);

        let composed = store
            .list(
                FilterOptions {
                    ids: Some(&[tagged_id, other_id]),
                    tags: Some(&["bug".into()]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(composed.len(), 1);
        assert_eq!(composed[0].id, tagged_id);

        let empty = store
            .list(
                FilterOptions {
                    ids: Some(&[]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn delete_existing_returns_true() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(store.delete(id).await.unwrap());
        assert!(
            store
                .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn identifiers_survive_deletion_vacuum_and_reopen() {
        let (store, tmp) = fresh().await;
        let first = store
            .insert("first", &V1, InsertOptions::default())
            .await
            .unwrap();
        let deleted = store
            .insert("deleted", &V2, InsertOptions::default())
            .await
            .unwrap();
        assert!(store.delete(deleted).await.unwrap());
        let surviving = store
            .insert("surviving", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(surviving > deleted);
        assert!(!store.delete(deleted).await.unwrap());
        assert!(store.delete(first).await.unwrap());

        // Checking maintenance with a gap before the surviving identifier
        store
            .write_conn
            .lock()
            .await
            .execute("vacuum", ())
            .await
            .unwrap();
        let memories = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].id, surviving);
        assert!(store.delete(surviving).await.unwrap());
        drop(store);

        // Checking the persisted sequence after every memory has been deleted
        let store = MemoryStore::open(tmp.path(), "test-model", 2)
            .await
            .unwrap();
        let next = store
            .insert("next", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(next > surviving);
    }

    #[tokio::test]
    async fn delete_missing_returns_false() {
        let (store, _tmp) = fresh().await;
        assert!(!store.delete(999).await.unwrap());
    }

    #[tokio::test]
    async fn list_filters_by_tags() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "a",
                &V1,
                InsertOptions {
                    tags: &["bug".into(), "config".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert(
                "b",
                &V1,
                InsertOptions {
                    tags: &["bug".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("c", &V1, InsertOptions::default())
            .await
            .unwrap();

        let bug_only = store
            .list(
                FilterOptions {
                    tags: Some(&["bug".into()]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(bug_only.len(), 2);

        let both = store
            .list(
                FilterOptions {
                    tags: Some(&["bug".into(), "config".into()]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].content, "a");

        let repeated = FilterOptions {
            tags: Some(&["bug".into(), "bug".into(), "config".into()]),
            ..Default::default()
        };
        let matches = store
            .list(repeated, 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].content, "a");
        let compact = store
            .list_compact(
                FilterOptions {
                    tags: Some(&["bug".into(), "bug".into()]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(compact.len(), 2);

        // empty slice = no filter
        let all = store
            .list(
                FilterOptions {
                    tags: Some(&[]),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn search_filters_by_tags() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "tagged",
                &V1,
                InsertOptions {
                    tags: &["rust".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("untagged", &V2, InsertOptions::default())
            .await
            .unwrap();

        let results = store
            .search(
                "",
                &V1,
                FilterOptions {
                    tags: Some(&["rust".into()]),
                    ..Default::default()
                },
                10,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0.content, "tagged");

        let repeated = store
            .search(
                "",
                &V1,
                FilterOptions {
                    tags: Some(&["rust".into(), "rust".into()]),
                    ..Default::default()
                },
                10,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(repeated.len(), 1);
        assert_eq!(repeated[0].0.content, "tagged");
    }

    #[tokio::test]
    async fn tags_returns_counts() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    tags: &["a".into(), "b".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert(
                "y",
                &V1,
                InsertOptions {
                    tags: &["a".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("z", &V1, InsertOptions::default())
            .await
            .unwrap();

        let counts = store.tags().await.unwrap();
        assert_eq!(counts.len(), 2);
        // ordered by count desc: "a" (2) before "b" (1)
        assert_eq!(counts[0], ("a".into(), 2));
        assert_eq!(counts[1], ("b".into(), 1));
    }

    #[tokio::test]
    async fn insert_and_update_drop_blank_tags_consistently() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "tagged",
                &V1,
                InsertOptions {
                    tags: &["rust".into(), String::new(), "  ".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .tags,
            ["rust"]
        );

        store
            .update(
                id,
                UpdateOptions {
                    tags: Some(&[String::new(), "go".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .tags,
            ["go"]
        );
        assert_eq!(store.tags().await.unwrap(), [("go".into(), 1)]);
    }

    #[tokio::test]
    async fn update_content() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("old", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(
            store
                .update(
                    id,
                    UpdateOptions {
                        content: Some("new"),
                        embedding: Some(&V2),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .content,
            "new"
        );
        let results = store
            .search(
                "",
                &V2,
                FilterOptions::default(),
                1,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(results[0].0.id, id);
        assert_eq!(results[0].1, 0.0);
    }

    #[tokio::test]
    async fn update_rejects_content_without_embedding_atomically() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("old", &V1, InsertOptions::default())
            .await
            .unwrap();
        let before = serde_json::to_value(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap(),
        )
        .unwrap();
        let error = store
            .update(
                id,
                UpdateOptions {
                    content: Some("new"),
                    summary: Some("new summary"),
                    tags: Some(&["new".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "replacement content requires an embedding"
        );
        assert_eq!(
            serde_json::to_value(
                store
                    .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                    .await
                    .unwrap(),
            )
            .unwrap(),
            before
        );
        assert!(store.tags().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_rejects_blank_summary() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    summary: "summ",
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let error = store
            .update(
                id,
                UpdateOptions {
                    summary: Some(""),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "summary must not be blank");
        assert_eq!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .summary,
            "summ"
        );
    }

    #[tokio::test]
    async fn update_clears_context_on_empty_string() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    context: Some("initial context"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                id,
                UpdateOptions {
                    context: Some(""),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .context
                .is_none()
        );
    }

    #[tokio::test]
    async fn update_missing_row_returns_false() {
        let (store, _tmp) = fresh().await;
        assert!(
            !store
                .update(
                    999,
                    UpdateOptions {
                        content: Some("x"),
                        embedding: Some(&V1),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn update_no_fields_returns_false() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(!store.update(id, UpdateOptions::default()).await.unwrap());
    }

    #[tokio::test]
    async fn update_confidence_and_decay_rate() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        assert!(
            store
                .update(
                    id,
                    UpdateOptions {
                        confidence: Some(0.6),
                        decay_rate: Some(0.02),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );
        let m = &store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0];
        assert_eq!(m.confidence, 0.6);
        assert_eq!(m.decay_rate, 0.02);

        for (confidence, decay_rate, expected_confidence, expected_decay_rate) in
            [(2.0, -1.0, 1.0, 0.0), (-1.0, 2.0, 0.0, 1.0)]
        {
            assert!(
                store
                    .update(
                        id,
                        UpdateOptions {
                            confidence: Some(confidence),
                            decay_rate: Some(decay_rate),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap()
            );
            let rows = store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap();
            assert_eq!(rows[0].confidence, expected_confidence);
            assert_eq!(rows[0].decay_rate, expected_decay_rate);
        }
    }

    #[tokio::test]
    async fn update_rejects_non_finite_values_atomically() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("old", &V1, InsertOptions::default())
            .await
            .unwrap();
        let before = serde_json::to_value(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap(),
        )
        .unwrap();
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for (field, confidence, decay_rate) in
                [("confidence", value, 0.0), ("decay_rate", 1.0, value)]
            {
                let error = store
                    .update(
                        id,
                        UpdateOptions {
                            content: Some("new"),
                            embedding: Some(&V2),
                            tags: Some(&["new".into()]),
                            confidence: Some(confidence),
                            decay_rate: Some(decay_rate),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error.to_string(), format!("{field} must be finite"));
                assert_eq!(
                    serde_json::to_value(
                        store
                            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                            .await
                            .unwrap(),
                    )
                    .unwrap(),
                    before
                );
            }
        }
        assert!(store.tags().await.unwrap().is_empty());
        let results = store
            .search(
                "",
                &V1,
                FilterOptions::default(),
                1,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(results[0].1, 0.0);
    }

    #[tokio::test]
    async fn update_bumps_last_seen_at() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        let before = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0]
            .last_seen_at;
        // Small sleep so the new timestamp is strictly greater
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        store
            .update(
                id,
                UpdateOptions {
                    content: Some("updated"),
                    embedding: Some(&V1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let after = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0]
            .last_seen_at;
        assert!(after > before, "last_seen_at should increase after update");
    }

    #[tokio::test]
    async fn effective_confidence_no_decay() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    confidence: Some(0.8),
                    decay_rate: Some(0.0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let m = &store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0];
        assert_eq!(m.effective_confidence(), 0.8);
    }

    #[tokio::test]
    async fn effective_confidence_decays_over_time() {
        // Confidence starts at 1.0 with a very high decay rate so even a
        // sub-second-old memory drops visibly when we fake an old seen_at
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "x",
                &V1,
                InsertOptions {
                    confidence: Some(1.0),
                    decay_rate: Some(0.5),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Forcing last_seen_at to 30 days ago via a direct update
        let thirty_days_ago = unix_secs() - 30 * 86400;
        let conn = store.write_conn.lock().await;
        conn.execute(
            "update memories set last_seen_at = ? where rowid = ?",
            libsql::params![thirty_days_ago, id],
        )
        .await
        .unwrap();
        let m = &store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0];
        // 30 days * 0.5/day = 15 decay: 1.0 - 15 = -14, clamped to 0.0
        assert_eq!(m.effective_confidence(), 0.0);
    }

    #[tokio::test]
    async fn age_days_freshly_inserted() {
        let (store, _tmp) = fresh().await;
        store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        let m = &store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap()[0];
        assert_eq!(m.age_days(), 0);
    }

    #[tokio::test]
    async fn search_orders_by_cosine_distance() {
        let (store, tmp) = fresh().await;
        // V1=[1,0] and V2=[0,1] are orthogonal unit vectors; cosine distance
        // between V1 and V1 is 0, between V1 and V2 is 1
        let id1 = store
            .insert("first", &V1, InsertOptions::default())
            .await
            .unwrap();
        let id2 = store
            .insert("second", &V2, InsertOptions::default())
            .await
            .unwrap();

        // Reopening the database to exercise persisted vector index compatibility
        drop(store);
        let store = MemoryStore::open(tmp.path(), "test-model", 2)
            .await
            .unwrap();

        // Checking pure cosine order when no lexical unit matches
        let results = store
            .search(
                "unmatched query",
                &V1,
                FilterOptions::default(),
                2,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].0.id, id1,
            "nearest result should be the V1 memory"
        );
        assert_eq!(results[1].0.id, id2);
        assert!(
            results[0].1 < results[1].1,
            "closer result must have smaller distance"
        );
    }

    #[tokio::test]
    async fn search_keeps_semantic_answer_ahead_of_distant_verbatim_mentions() {
        let (store, _tmp) = fresh().await;
        let tags = ["in-scope".to_owned()];
        let opts = || InsertOptions {
            tags: &tags,
            ..Default::default()
        };
        let answer = store
            .insert(
                "Refresh the auth token under a single-flight lock",
                &V1,
                opts(),
            )
            .await
            .unwrap();
        // Filling the vector pool with closer rows while keeping 16 literal mentions in range for FTS
        for _ in 0..40 {
            store
                .insert("Other implementation notes", &[0.8, 0.6], opts())
                .await
                .unwrap();
        }
        for _ in 0..16 {
            store
                .insert("Unanswered request: token refresh", &V2, opts())
                .await
                .unwrap();
        }
        let results = store
            .search(
                "token refresh",
                &V1,
                FilterOptions {
                    tags: Some(&tags),
                    ..Default::default()
                },
                10,
                SearchCutoffs::default(),
            )
            .await
            .unwrap();
        assert_eq!(results[0].0.id, answer);
        assert!(
            results
                .iter()
                .any(|(memory, _)| memory.content.contains("token refresh"))
        );
    }

    #[tokio::test]
    async fn search_recalls_literal_phrases_outside_cosine_pool() {
        let (store, _tmp) = fresh().await;
        let tags = ["in-scope".to_owned()];
        let opts = || InsertOptions {
            tags: &tags,
            ..Default::default()
        };
        let phrases = [
            "ABC-123",
            "#123",
            "owner/repo#123",
            "AB#123",
            "OPS_2-123",
            "src/db/store.rs",
            "error: \"disk full\"",
            "::",
            "!!!",
            "a#a",
            "équipe#42",
            "part\0part",
        ];

        // Keeping all literal matches beyond the 40-row cosine pool
        let decoys = phrases.map(|phrase| format!("x{phrase} {phrase}_more"));
        let decoys = format!("ABC 123 AB 123 OPS 2-123 {}", decoys.join(" "));
        for _ in 0..40 {
            store.insert(&decoys, &[0.8, 0.6], opts()).await.unwrap();
        }
        for phrase in phrases {
            let content = match phrase {
                "a#a" => "xa#a#a".to_owned(),
                "OPS_2-123" => "prefix\0ops_2-123".to_owned(),
                _ => format!("See ({}).", phrase.to_ascii_lowercase()),
            };
            let id = store.insert(&content, &V2, opts()).await.unwrap();
            for tags in [Some(tags.as_slice()), None] {
                let results = store
                    .search(
                        &format!(" {phrase} "),
                        &V1,
                        FilterOptions {
                            tags,
                            ..Default::default()
                        },
                        10,
                        SearchCutoffs::default(),
                    )
                    .await
                    .unwrap();
                let (found, distance) = results
                    .iter()
                    .take(3)
                    .find(|(memory, _)| memory.id == id)
                    .unwrap_or_else(|| panic!("{phrase} did not reach the top three"));
                assert_eq!(*distance, 1.0);
                assert_eq!(found.content, content);
                assert!(results.len() <= 10);
            }
        }
    }

    #[tokio::test]
    async fn literal_search_merges_without_duplicates_and_respects_filters() {
        let (store, _tmp) = fresh().await;
        let tags = ["in-scope".to_owned()];
        let confidence = |score| InsertOptions {
            tags: &tags,
            confidence: Some(score),
            ..Default::default()
        };
        let near = store.insert("ABC-123", &V1, confidence(0.5)).await.unwrap();
        let far = store.insert("abc-123", &V2, confidence(0.8)).await.unwrap();
        let other = store
            .insert("not literal", &V1, confidence(1.0))
            .await
            .unwrap();
        store
            .insert("ABC-123", &V1, InsertOptions::default())
            .await
            .unwrap();

        for (max_distance, min_confidence, expected) in [
            (None, None, &[near, far, other][..]),
            (None, Some(0.8), &[far, other]),
            (Some(0.0), None, &[near, other]),
            (Some(0.0), Some(0.8), &[other]),
        ] {
            let results = store
                .search(
                    "ABC-123",
                    &V1,
                    FilterOptions {
                        tags: Some(&tags),
                        ..Default::default()
                    },
                    10,
                    SearchCutoffs {
                        max_distance,
                        min_confidence,
                    },
                )
                .await
                .unwrap();
            let ids: Vec<_> = results.iter().map(|(memory, _)| memory.id).collect();
            assert_eq!(ids, expected);
        }
    }

    #[tokio::test]
    async fn search_applies_cutoffs_before_result_limit() {
        let (store, _tmp) = fresh().await;
        let close = store
            .insert(
                "rust",
                &V1,
                InsertOptions {
                    confidence: Some(0.8),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let decayed = store
            .insert(
                "rust programming",
                &V1,
                InsertOptions {
                    decay_rate: Some(0.5),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let far = store
            .insert("rust programming language", &V2, InsertOptions::default())
            .await
            .unwrap();
        store
            .write_conn
            .lock()
            .await
            .execute(
                "update memories set last_seen_at = ? where rowid = ?",
                libsql::params![unix_secs() - 86400, decayed],
            )
            .await
            .unwrap();

        // Checking each cutoff alone and both inclusive boundaries together
        for (max_distance, min_confidence, expected) in [
            (None, None, &[close, far][..]),
            (Some(0.0), None, &[close, decayed]),
            (None, Some(0.8), &[close, far]),
            (Some(0.0), Some(0.8), &[close]),
            (Some(0.0), Some(1.0), &[]),
        ] {
            let results = store
                .search(
                    "rust programming language",
                    &V1,
                    FilterOptions::default(),
                    2,
                    SearchCutoffs {
                        max_distance,
                        min_confidence,
                    },
                )
                .await
                .unwrap();
            let ids: Vec<_> = results.iter().map(|(memory, _)| memory.id).collect();
            assert_eq!(ids, expected);
        }
    }

    #[tokio::test]
    async fn list_filters_by_memory_type() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "architectural choice",
                &V1,
                InsertOptions {
                    memory_type: MemoryType::Decision,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert(
                "known defect",
                &V1,
                InsertOptions {
                    memory_type: MemoryType::Issue,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("no type", &V1, InsertOptions::default())
            .await
            .unwrap();

        let decisions = store
            .list(
                FilterOptions {
                    memory_type: Some(MemoryType::Decision),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].content, "architectural choice");

        let issues = store
            .list(
                FilterOptions {
                    memory_type: Some(MemoryType::Issue),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].content, "known defect");

        let all = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn update_memory_type() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "general note",
                &V1,
                InsertOptions {
                    memory_type: MemoryType::Reference,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                id,
                UpdateOptions {
                    memory_type: Some(MemoryType::Project),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].memory_type, Some(MemoryType::Project));
    }

    #[tokio::test]
    async fn insert_and_list_roundtrip_with_status() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "fix login crash",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        status: Some(MemoryStatus::Open),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].attrs.status, Some(MemoryStatus::Open));
    }

    #[tokio::test]
    async fn list_filters_by_status() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "open issue",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        status: Some(MemoryStatus::Open),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert(
                "resolved issue",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        status: Some(MemoryStatus::Resolved),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("no status", &V1, InsertOptions::default())
            .await
            .unwrap();

        let open = store
            .list(
                FilterOptions {
                    status: Some(MemoryStatus::Open),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].content, "open issue");

        let resolved = store
            .list(
                FilterOptions {
                    status: Some(MemoryStatus::Resolved),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].content, "resolved issue");

        let all = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn update_status() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "track this",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        status: Some(MemoryStatus::Open),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let updated = store
            .update(
                id,
                UpdateOptions {
                    attrs: Some(MemoryAttrs {
                        status: Some(MemoryStatus::Resolved),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(updated);

        let rows = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].attrs.status, Some(MemoryStatus::Resolved));
    }

    #[tokio::test]
    async fn insert_batch_empty_returns_empty() {
        let (store, _tmp) = fresh().await;
        let ids = store.insert_batch(vec![]).await.unwrap();
        assert!(ids.is_empty());
    }

    #[tokio::test]
    async fn insert_batch_rejects_blank_summary() {
        let (store, _tmp) = fresh().await;
        let error = store
            .insert_batch(vec![BatchInsertItem {
                content: "content".into(),
                embedding: V1.to_vec(),
                summary: "  ".into(),
                tags: vec![],
                context: None,
                confidence: 1.0,
                decay_rate: 0.0,
                memory_type: MemoryType::Project,
                attrs: MemoryAttrs::default(),
                relations: vec![],
                refs: vec![],
            }])
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "summary must not be blank");
        assert!(
            store
                .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn insert_batch_rejects_non_finite_values_atomically() {
        let (store, _tmp) = fresh().await;
        let target_id = store
            .insert("target", &V1, InsertOptions::default())
            .await
            .unwrap();
        let item = |confidence, decay_rate| BatchInsertItem {
            content: "new".into(),
            embedding: V1.to_vec(),
            summary: "new summary".into(),
            tags: vec!["new".into()],
            context: None,
            confidence,
            decay_rate,
            memory_type: MemoryType::Project,
            attrs: MemoryAttrs::default(),
            relations: vec![(target_id, "related_to".into())],
            refs: vec![],
        };
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for (field, confidence, decay_rate) in
                [("confidence", value, 0.0), ("decay_rate", 1.0, value)]
            {
                let error = store
                    .insert_batch(vec![item(1.0, 0.0), item(confidence, decay_rate)])
                    .await
                    .unwrap_err();
                assert_eq!(error.to_string(), format!("{field} must be finite"));
            }
        }
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, target_id);
        assert!(store.tags().await.unwrap().is_empty());
        assert!(
            store
                .neighbors(target_id, None)
                .await
                .unwrap()
                .incoming
                .is_empty()
        );
    }

    #[tokio::test]
    async fn insert_batch_clamps_finite_confidence_and_decay_rate() {
        let (store, _tmp) = fresh().await;
        let items = [(2.0, -1.0), (-1.0, 2.0)]
            .into_iter()
            .map(|(confidence, decay_rate)| BatchInsertItem {
                content: "content".into(),
                embedding: V1.to_vec(),
                summary: "summary".into(),
                tags: vec![],
                context: None,
                confidence,
                decay_rate,
                memory_type: MemoryType::Project,
                attrs: MemoryAttrs::default(),
                relations: vec![],
                refs: vec![],
            })
            .collect();
        let ids = store.insert_batch(items).await.unwrap();
        let rows = store
            .list(FilterOptions::default(), 2, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].id, ids[1]);
        assert_eq!((rows[0].confidence, rows[0].decay_rate), (0.0, 1.0));
        assert_eq!(rows[1].id, ids[0]);
        assert_eq!((rows[1].confidence, rows[1].decay_rate), (1.0, 0.0));
    }

    #[tokio::test]
    async fn insert_batch_returns_ids_in_order() {
        let (store, _tmp) = fresh().await;
        let items = vec![
            BatchInsertItem {
                content: "first".into(),
                embedding: V1.to_vec(),
                summary: "s1".into(),
                tags: vec!["a".into()],
                context: None,
                confidence: 1.0,
                decay_rate: 0.0,
                memory_type: MemoryType::Project,
                attrs: MemoryAttrs {
                    status: Some(MemoryStatus::Open),
                    ..Default::default()
                },
                relations: vec![],
                refs: vec![],
            },
            BatchInsertItem {
                content: "second".into(),
                embedding: V2.to_vec(),
                summary: "s2".into(),
                tags: vec![],
                context: None,
                confidence: 0.8,
                decay_rate: 0.01,
                memory_type: MemoryType::Task,
                attrs: MemoryAttrs {
                    status: Some(MemoryStatus::Resolved),
                    ..Default::default()
                },
                relations: vec![],
                refs: vec![],
            },
        ];
        let ids = store.insert_batch(items).await.unwrap();
        assert_eq!(ids.len(), 2);
        assert!(ids[0] > 0);
        assert!(ids[1] > ids[0]);

        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        // list returns newest-first, so second item is at index 0
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, ids[1]);
        assert_eq!(rows[1].id, ids[0]);
        assert_eq!(
            store
                .list(FilterOptions::default(), 1, 1, ListOrder::CreatedAt)
                .await
                .unwrap()[0]
                .id,
            ids[0]
        );
        let compact = store
            .list_compact(FilterOptions::default(), 2, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(
            compact.iter().map(|m| m.id).collect::<Vec<_>>(),
            [ids[1], ids[0]]
        );
        let first = rows.iter().find(|m| m.content == "first").unwrap();
        let second = rows.iter().find(|m| m.content == "second").unwrap();
        assert_eq!(first.id, ids[0]);
        assert_eq!(second.id, ids[1]);
        assert_eq!(first.summary, "s1");
        assert_eq!(first.tags, ["a"]);
        assert_eq!(first.memory_type, Some(MemoryType::Project));
        assert_eq!(first.attrs.status, Some(MemoryStatus::Open));
        assert_eq!(second.attrs.status, Some(MemoryStatus::Resolved));
    }

    #[tokio::test]
    async fn insert_and_list_roundtrip_with_severity() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "sql injection in login",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        severity: Some(MemoryAttrSeverity::Critical),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].attrs.severity, Some(MemoryAttrSeverity::Critical));
    }

    #[tokio::test]
    async fn list_filters_by_severity() {
        let (store, _tmp) = fresh().await;
        store
            .insert(
                "critical bug",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        severity: Some(MemoryAttrSeverity::Critical),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert(
                "low priority",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        severity: Some(MemoryAttrSeverity::Low),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .insert("no severity", &V1, InsertOptions::default())
            .await
            .unwrap();

        let critical = store
            .list(
                FilterOptions {
                    severity: Some(MemoryAttrSeverity::Critical),
                    ..Default::default()
                },
                10,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert_eq!(critical.len(), 1);
        assert_eq!(critical[0].content, "critical bug");

        let all = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn update_severity() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert(
                "medium issue",
                &V1,
                InsertOptions {
                    attrs: Some(MemoryAttrs {
                        severity: Some(MemoryAttrSeverity::Medium),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                id,
                UpdateOptions {
                    attrs: Some(MemoryAttrs {
                        severity: Some(MemoryAttrSeverity::High),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert_eq!(rows[0].attrs.severity, Some(MemoryAttrSeverity::High));
    }

    #[tokio::test]
    async fn insert_and_list_roundtrip_with_relations() {
        let (store, _tmp) = fresh().await;
        // Inserting targets before creating links
        let target_id = store
            .insert("target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let other_target_id = store
            .insert("other target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let id = store
            .insert(
                "source with links",
                &V1,
                InsertOptions {
                    relations: &[
                        (target_id, "caused_by".to_owned()),
                        (other_target_id, "related_to".to_owned()),
                    ],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        let source = rows.iter().find(|m| m.id == id).unwrap();
        let mut expected = std::collections::BTreeMap::new();
        expected.insert(target_id.to_string(), "caused_by".to_owned());
        expected.insert(other_target_id.to_string(), "related_to".to_owned());
        assert_eq!(source.relations, expected);
    }

    #[tokio::test]
    async fn graph_queries_return_compact_memory_summaries() {
        let (store, _tmp) = fresh().await;
        let target_id = store
            .insert(
                "target content",
                &V2,
                InsertOptions {
                    summary: "target\0summary",
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let source_id = store
            .insert(
                "source content",
                &V1,
                InsertOptions {
                    summary: "source summary",
                    relations: &[(target_id, "related_to".to_owned())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let neighbors = store.neighbors(source_id, None).await.unwrap();
        assert_eq!(
            neighbors.outgoing[0].memory.as_ref().unwrap().summary,
            "target\0summary"
        );

        let hubs = store.hubs(10).await.unwrap();
        assert_eq!(
            hubs.iter().find(|hub| hub.id == target_id).unwrap().summary,
            "target\0summary"
        );

        let traversal = store
            .traverse(source_id, 1, None, TraverseDirection::Out)
            .await
            .unwrap();
        let summaries: Vec<_> = traversal
            .nodes
            .iter()
            .map(|node| node.memory.summary.as_str())
            .collect();
        assert_eq!(summaries, ["source summary", "target\0summary"]);

        let path = store.path(source_id, target_id, 1).await.unwrap().unwrap();
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].memory.summary, "source summary");
        assert_eq!(path[1].memory.summary, "target\0summary");
    }

    #[tokio::test]
    async fn traversal_limits_unique_edges_in_both_directions() {
        let (store, _tmp) = fresh().await;
        let writer = store.write_conn.lock().await;
        writer
            .execute(
                "with recursive series(n) as (
                     values (1) union all select n + 1 from series where n < 23
                 )
                 insert into memories (id, content, summary, created_at, updated_at)
                 select n, '', '', 0, 0 from series",
                (),
            )
            .await
            .unwrap();
        for count in [TRAVERSE_EDGE_LIMIT, TRAVERSE_EDGE_LIMIT + 1] {
            writer
                .execute(
                    "insert or ignore into memory_relations (from_id, to_id, kind)
                     select a.id, b.id, 'link' from memories a cross join memories b
                     where a.id != b.id order by a.id, b.id limit ?",
                    libsql::params![count as i64],
                )
                .await
                .unwrap();
            let result = store
                .traverse(1, 2, Some("link"), TraverseDirection::Both)
                .await
                .unwrap();
            assert_eq!(result.nodes.len(), 23);
            assert_eq!(result.edges.len(), TRAVERSE_EDGE_LIMIT);
            assert!(result.edges.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(result.truncated, count > TRAVERSE_EDGE_LIMIT);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_read_snapshot_survives_concurrent_commit_without_leaking() {
        let (store, _tmp) = fresh().await;
        let store = std::sync::Arc::new(store);
        let target_id = store
            .insert(
                "target",
                &V2,
                InsertOptions {
                    summary: "target summary",
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let source_id = store
            .insert(
                "source",
                &V1,
                InsertOptions {
                    summary: "source summary",
                    relations: &[(target_id, "related_to".into())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Establishing the graph snapshot before allowing the writer to commit
        let tx = store.read_transaction().await.unwrap();
        let discovered_id = {
            let mut rows = tx
                .query(
                    "select to_id from memory_relations where from_id = ?",
                    libsql::params![source_id],
                )
                .await
                .unwrap();
            rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap()
        };
        assert_eq!(discovered_id, target_id);
        let writer_store = store.clone();
        tokio::spawn(async move {
            assert!(writer_store.delete(target_id).await.unwrap());
            assert!(
                writer_store
                    .update(
                        source_id,
                        UpdateOptions {
                            summary: Some("changed summary"),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap()
            );
        })
        .await
        .unwrap();

        // Checking that independent reads see commits while graph hydration keeps its snapshot
        assert!(store.read_conn.is_autocommit());
        assert!(!store.contains(target_id).await.unwrap());
        let (neighbors, traversal, path) = tokio::join!(
            store.neighbors(source_id, None),
            store.traverse(source_id, 2, None, TraverseDirection::Out),
            store.path(source_id, target_id, 2),
        );
        assert!(neighbors.unwrap().outgoing.is_empty());
        let traversal = traversal.unwrap();
        assert_eq!(traversal.nodes.len(), 1);
        assert_eq!(traversal.nodes[0].memory.summary, "changed summary");
        assert!(path.unwrap().is_none());
        let summaries = fetch_memory_summaries_by_ids(&tx, &[source_id, discovered_id])
            .await
            .unwrap();
        assert_eq!(summaries[&source_id].summary, "source summary");
        assert_eq!(summaries[&target_id].summary, "target summary");
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn path_keeps_a_wide_frontier_and_breaks_shortest_path_ties() {
        let (store, _tmp) = fresh().await;
        let writer = store.write_conn.lock().await;
        writer
            .execute(
                "with recursive series(n) as (
                     values (1) union all select n + 1 from series where n < 33003
                 )
                 insert into memories (id, content, summary, created_at, updated_at)
                 select n, '', '', 0, 0 from series",
                (),
            )
            .await
            .unwrap();
        writer
            .execute(
                "insert into memory_relations (from_id, to_id, kind)
                 select 1, id, 'step' from memories where id >= 3",
                (),
            )
            .await
            .unwrap();
        writer
            .execute(
                "insert into memory_relations (from_id, to_id, kind)
                 values (33003, 2, 'alternate'), (33002, 2, 'zeta'), (33002, 2, 'alpha')",
                (),
            )
            .await
            .unwrap();
        drop(writer);

        let path = store.path(1, 2, 2).await.unwrap().unwrap();
        let steps: Vec<_> = path
            .iter()
            .map(|step| (step.memory.id, step.via_kind.as_deref()))
            .collect();
        assert_eq!(
            steps,
            [(1, None), (33002, Some("step")), (2, Some("alpha"))]
        );
    }

    #[tokio::test]
    async fn path_rejects_missing_intermediate_memory() {
        let (store, _tmp) = fresh().await;
        let target_id = store
            .insert("target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let middle_id = store
            .insert(
                "middle",
                &V1,
                InsertOptions {
                    relations: &[(target_id, "related_to".into())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let source_id = store
            .insert(
                "source",
                &V1,
                InsertOptions {
                    relations: &[(middle_id, "related_to".into())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let path = store.path(source_id, target_id, 2).await.unwrap().unwrap();
        assert_eq!(
            path.iter().map(|step| step.memory.id).collect::<Vec<_>>(),
            [source_id, middle_id, target_id]
        );

        // Simulating a dangling intermediate node without normal deletion cleanup
        store
            .write_conn
            .lock()
            .await
            .execute(
                "delete from memories where rowid = ?",
                libsql::params![middle_id],
            )
            .await
            .unwrap();
        let error = store
            .path(source_id, target_id, 2)
            .await
            .err()
            .expect("dangling path must fail");
        assert_eq!(
            error.to_string(),
            format!("path references missing memory identifier: {middle_id}")
        );
    }

    #[tokio::test]
    async fn insert_rejects_missing_relation_target_atomically() {
        let (store, _tmp) = fresh().await;
        let error = store
            .insert(
                "invalid source",
                &V1,
                InsertOptions {
                    relations: &[(999, "related_to".to_owned())],
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("missing memory identifiers"));
        assert!(
            store
                .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_target_removes_incoming_relation_from_both_stores() {
        let (store, _tmp) = fresh().await;
        let target_id = store
            .insert("target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let source_id = store
            .insert(
                "source",
                &V1,
                InsertOptions {
                    relations: &[(target_id, "related_to".to_owned())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(store.delete(target_id).await.unwrap());
        let source_ids = [source_id];
        let memories = store
            .list(
                FilterOptions {
                    ids: Some(&source_ids),
                    ..Default::default()
                },
                1,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        assert!(memories[0].relations.is_empty());
        assert!(
            store
                .neighbors(source_id, None)
                .await
                .unwrap()
                .outgoing
                .is_empty()
        );
    }

    #[tokio::test]
    async fn insert_with_empty_relations_roundtrips() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("no links", &V1, InsertOptions::default())
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 10, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert!(
            rows.iter()
                .find(|m| m.id == id)
                .unwrap()
                .relations
                .is_empty()
        );
    }

    #[tokio::test]
    async fn update_relations() {
        let (store, _tmp) = fresh().await;
        let first_target = store
            .insert("first target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let second_target = store
            .insert("second target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let replacement_target = store
            .insert("replacement target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let id = store
            .insert(
                "with links",
                &V1,
                InsertOptions {
                    relations: &[
                        (first_target, "blocks".to_owned()),
                        (second_target, "blocks".to_owned()),
                    ],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                id,
                UpdateOptions {
                    relations: Some(&[(replacement_target, "causes".to_owned())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let ids = [id];
        let rows = store
            .list(
                FilterOptions {
                    ids: Some(&ids),
                    ..Default::default()
                },
                1,
                0,
                ListOrder::CreatedAt,
            )
            .await
            .unwrap();
        let expected = std::collections::BTreeMap::from([(
            replacement_target.to_string(),
            "causes".to_owned(),
        )]);
        assert_eq!(rows[0].relations, expected);
    }

    #[tokio::test]
    async fn update_relations_to_empty_clears_list() {
        let (store, _tmp) = fresh().await;
        let target_id = store
            .insert("target", &V2, InsertOptions::default())
            .await
            .unwrap();
        let id = store
            .insert(
                "with links",
                &V1,
                InsertOptions {
                    relations: &[(target_id, "blocks".to_owned())],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update(
                id,
                UpdateOptions {
                    relations: Some(&[]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let rows = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert!(rows[0].relations.is_empty());
    }

    #[tokio::test]
    async fn revalidate_batch_empty_returns_zero() {
        let (store, _tmp) = fresh().await;
        let count = store.revalidate_batch(&[]).await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn revalidate_batch_bumps_last_seen_at() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        let before = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        let before_last_seen = before[0].last_seen_at;
        let before_updated = before[0].updated_at;
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let count = store.revalidate_batch(&[id]).await.unwrap();
        assert_eq!(count, 1);
        let after = store
            .list(FilterOptions::default(), 1, 0, ListOrder::CreatedAt)
            .await
            .unwrap();
        assert!(
            after[0].last_seen_at > before_last_seen,
            "last_seen_at should increase after revalidate"
        );
        assert_eq!(after[0].updated_at, before_updated);
    }

    #[tokio::test]
    async fn revalidate_batch_skips_missing_ids() {
        let (store, _tmp) = fresh().await;
        let id = store
            .insert("x", &V1, InsertOptions::default())
            .await
            .unwrap();
        // Mix one real id with one nonexistent id
        let count = store.revalidate_batch(&[id, id + 999]).await.unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn revalidate_batch_multiple_ids() {
        let (store, _tmp) = fresh().await;
        let id1 = store
            .insert("a", &V1, InsertOptions::default())
            .await
            .unwrap();
        let id2 = store
            .insert("b", &V2, InsertOptions::default())
            .await
            .unwrap();
        let count = store.revalidate_batch(&[id1, id2]).await.unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn open_rejects_embedding_model_mismatch() {
        let tmp = NamedTempFile::new().unwrap();
        MemoryStore::open(tmp.path(), "first-model", 2)
            .await
            .unwrap();
        let error = MemoryStore::open(tmp.path(), "second-model", 2)
            .await
            .err()
            .expect("mismatched model should fail");
        assert!(
            error.to_string().contains("mismatch"),
            "error message should mention mismatch: {error}"
        );
    }
}
