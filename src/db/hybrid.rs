use std::collections::HashSet;

use anyhow::Result;
use libsql::Connection;

use super::{helpers::contains_literal_phrase, types::Memory};

const MAX_CHUNKS: usize = 16;
const BOUNDARY_RECHECK_ROWS: usize = 64;
const LONG_PHRASE_PREFIX_BYTES: usize = 128;
const RRF_OFFSET: usize = 60;

pub(super) struct Unit {
    literal: String,
    weight: f64,
    pub(super) ids: Vec<i64>,
}

/// Finds candidate identifiers and bounded global frequencies, rarest first.
pub(super) async fn lexicon(conn: &Connection, query: &str, cap: usize) -> Result<Vec<Unit>> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    // Reading NUL rows separately because the trigram tokenizer stops at NUL
    let mut nul = Vec::new();
    let mut rows = conn
        .query(
            "select id, cast(content as blob) from memories indexed by memories_nul_idx
             where instr(content, char(0)) > 0",
            (),
        )
        .await?;
    while let Some(row) = rows.next().await? {
        nul.push((
            row.get::<i64>(0)?,
            String::from_utf8(row.get(1)?)?.to_ascii_lowercase(),
        ));
    }

    // Probing global frequencies before applying result filters
    let mut lexicon = Vec::new();
    for (text, retry) in query_units(&query) {
        let whole = text == query;
        let mut literal = text;
        let fallback = retry
            .then(|| text.trim_matches(|ch: char| !ch.is_alphanumeric()))
            .filter(|trimmed| *trimmed != text && indexable(trimmed));
        // Letting only verified punctuation matches suppress a retry
        let Some(mut ids) = probe(conn, literal, &nul, cap, whole, fallback.is_some()).await?
        else {
            continue;
        };
        if let Some(trimmed) = fallback.filter(|_| ids.is_empty()) {
            literal = trimmed;
            let Some(retried) = probe(conn, literal, &nul, cap, false, false).await? else {
                continue;
            };
            ids = retried;
        }
        let weight = rarity(ids.len(), cap);
        if weight > 0.0 && !lexicon.iter().any(|unit: &Unit| unit.literal == literal) {
            lexicon.push(Unit {
                literal: literal.to_owned(),
                ids,
                weight,
            });
        }
    }
    lexicon.sort_by_key(|unit| unit.ids.len());
    Ok(lexicon)
}

/// Fuses cosine rank with verified lexical rank while retaining real distances.
pub(super) fn rank(
    mut candidates: Vec<(Memory, f64)>,
    vector_count: usize,
    units: &[Unit],
    limit: usize,
) -> Vec<(Memory, f64)> {
    if units.is_empty() {
        candidates.truncate(limit);
        return candidates;
    }

    // Ranking by weighted matches and discarding unverified trigram-only candidates
    let mut scored: Vec<_> = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(index, (memory, distance))| {
            let weight = matched_weight(&memory.content, units);
            (index < vector_count || weight > 0.0).then_some((memory, distance, weight, index))
        })
        .collect();
    let tie = |a: &(Memory, f64, f64, usize), b: &(Memory, f64, f64, usize)| {
        a.1.total_cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id))
    };
    scored.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| tie(a, b)));

    // Using zero contribution for a row absent from either ranking
    let reciprocal = |index| 1.0 / (RRF_OFFSET + 1 + index) as f64;
    for (lexical_rank, (_, _, score, vector_rank)) in scored.iter_mut().enumerate() {
        let semantic = if *vector_rank < vector_count {
            reciprocal(*vector_rank)
        } else {
            0.0
        };
        let lexical = if *score > 0.0 {
            reciprocal(lexical_rank)
        } else {
            0.0
        };
        *score = semantic + lexical;
    }
    scored.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| tie(a, b)));
    scored
        .into_iter()
        .take(limit)
        .map(|(memory, distance, _, _)| (memory, distance))
        .collect()
}

fn indexable(text: &str) -> bool {
    text.chars().nth(2).is_some() && !text.contains('\0')
}

fn query_units(query: &str) -> Vec<(&str, bool)> {
    let chunks: Vec<_> = query.split_whitespace().take(MAX_CHUNKS + 1).collect();
    let mut units = vec![(query, chunks.as_slice() == [query] && indexable(query))];
    if chunks.len() <= MAX_CHUNKS {
        for chunk in chunks {
            if indexable(chunk) && !units.iter().any(|&(text, _)| text == chunk) {
                units.push((chunk, true));
            }
        }
    }
    units
}

fn rarity(df: usize, cap: usize) -> f64 {
    if (1..=cap).contains(&df) {
        ((cap + 1) as f64 / df as f64).ln()
    } else {
        0.0
    }
}

fn matched_weight(content: &str, units: &[Unit]) -> f64 {
    let folded = content.to_ascii_lowercase();
    units
        .iter()
        .filter(|unit| contains_literal_phrase(&folded, &unit.literal))
        .map(|unit| unit.weight)
        .sum()
}

async fn probe(
    conn: &Connection,
    unit: &str,
    nul: &[(i64, String)],
    cap: usize,
    whole: bool,
    verify_boundaries: bool,
) -> Result<Option<Vec<i64>>> {
    if !indexable(unit) {
        return recheck(
            conn,
            "select rowid, cast(content as blob) from memories
             where instr(lower(content), ?) > 0 limit ?",
            unit,
            unit,
            cap,
        )
        .await;
    }
    const FTS_RECHECK: &str = "select f.rowid, cast(m.content as blob) from memories_fts f
        cross join memories m on m.rowid = f.rowid where memories_fts match ? limit ?";
    let quote = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    // Probing a prefix to avoid a trigram expression proportional to a long paste
    let prefix = if whole {
        unit.floor_char_boundary(LONG_PHRASE_PREFIX_BYTES)
    } else {
        unit.len()
    };
    let mut ids = if verify_boundaries || prefix < unit.len() {
        let Some(ids) = recheck(conn, FTS_RECHECK, &quote(&unit[..prefix]), unit, cap).await?
        else {
            return Ok(None);
        };
        ids
    } else {
        let pattern = quote(unit);
        let mut rows = conn
            .query(
                "select rowid from memories_fts where memories_fts match ? limit ?",
                libsql::params![pattern.as_str(), cap as i64 + 1],
            )
            .await?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get(0)?);
        }
        // Rechecking whole phrases when trigram hits plus NUL rows could exceed the cap
        if ids.len() > cap || (whole && ids.len() + nul.len() > cap) {
            if !whole {
                return Ok(None);
            }
            let Some(ids) = recheck(conn, FTS_RECHECK, &pattern, unit, cap).await? else {
                return Ok(None);
            };
            ids
        } else {
            ids
        }
    };
    if !nul.is_empty() {
        let seen: HashSet<_> = ids.iter().copied().collect();
        ids.extend(
            nul.iter()
                .filter(|(id, content)| {
                    !seen.contains(id) && contains_literal_phrase(content, unit)
                })
                .take(cap + 1 - ids.len())
                .map(|&(id, _)| id),
        );
    }
    Ok(Some(ids))
}

/// Counts verified matches only if the full probe fits within its work budget.
async fn recheck(
    conn: &Connection,
    sql: &str,
    pattern: &str,
    unit: &str,
    cap: usize,
) -> Result<Option<Vec<i64>>> {
    let budget = cap + BOUNDARY_RECHECK_ROWS;
    let mut rows = conn
        .query(sql, libsql::params![pattern, budget as i64])
        .await?;
    let mut verified = Vec::new();
    let mut checked = 0;
    while let Some(row) = rows.next().await? {
        checked += 1;
        let content = String::from_utf8(row.get(1)?)?.to_ascii_lowercase();
        if contains_literal_phrase(&content, unit) {
            verified.push(row.get(0)?);
            if verified.len() > cap {
                return Ok(None);
            }
        }
    }
    Ok((checked < budget).then_some(verified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_keep_punctuation_and_bound_the_chunk_count() {
        assert_eq!(
            query_units("--flag #123 #123 at end?"),
            [
                ("--flag #123 #123 at end?", false),
                ("--flag", true),
                ("#123", true),
                ("end?", true),
            ]
        );
        assert_eq!(query_units("cap?"), [("cap?", true)]);
        assert_eq!(query_units("::"), [("::", false)]);
        let long = "abc ".repeat(MAX_CHUNKS + 1);
        assert_eq!(query_units(long.trim()), [(long.trim(), false)]);
    }

    #[tokio::test]
    async fn overflowing_whole_phrase_counts_boundary_matches() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "create table memories (content text);
             create virtual table memories_fts using fts5(content, tokenize='trigram');
             insert into memories values ('--flags'), ('x--flag'), ('--flags'), ('(--flag)');
             insert into memories_fts (rowid, content) select rowid, content from memories;",
        )
        .await
        .unwrap();
        assert_eq!(
            probe(&conn, "--flag", &[], 2, false, false).await.unwrap(),
            None
        );
        assert_eq!(
            probe(&conn, "--flag", &[], 2, true, false).await.unwrap(),
            Some(vec![4])
        );
        assert_eq!(
            probe(&conn, "--flags", &[], 1, true, false).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn long_phrase_prefix_still_requires_a_full_match() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "create table memories (content text);
             create virtual table memories_fts using fts5(content, tokenize='trigram');",
        )
        .await
        .unwrap();
        let prefix = "verified prefix ".repeat(20);
        let phrase = format!("{prefix} matches");
        conn.execute(
            "insert into memories values (?), (?)",
            libsql::params![prefix, phrase.as_str()],
        )
        .await
        .unwrap();
        conn.execute(
            "insert into memories_fts (rowid, content) select rowid, content from memories",
            (),
        )
        .await
        .unwrap();
        assert_eq!(
            probe(&conn, &phrase, &[], 4, true, false).await.unwrap(),
            Some(vec![2])
        );
    }

    #[tokio::test]
    async fn punctuation_fallback_ignores_boundary_collisions_but_keeps_verified_matches() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "create table memories (id integer primary key, content text);
            create index memories_nul_idx on memories (id) where instr(content, char(0)) > 0;
            create virtual table memories_fts using fts5(content, tokenize='trigram');",
        )
        .await
        .unwrap();
        for (id, content, expected, expected_ids) in [
            (1, "baking note ends with quartz", "quartz", &[1][..]),
            (2, "metaquartz?", "quartz", &[1, 2][..]),
            (3, "contains quartz?", "quartz?", &[3][..]),
        ] {
            conn.execute(
                "insert into memories values (?, ?)",
                libsql::params![id, content],
            )
            .await
            .unwrap();
            conn.execute(
                "insert into memories_fts (rowid, content) values (?, ?)",
                libsql::params![id, content],
            )
            .await
            .unwrap();
            for query in ["quartz?", "zzz quartz?"] {
                let units = lexicon(&conn, query, 40).await.unwrap();
                assert_eq!(units.len(), 1);
                assert_eq!(units[0].literal, expected);
                assert_eq!(units[0].ids, expected_ids);
                assert_eq!(matched_weight("metaquartz?", &units), 0.0);
            }
        }
    }

    #[test]
    fn coverage_weights_only_verified_units() {
        let rare = rarity(1, 4);
        let less_rare = rarity(4, 4);
        assert!(rare > less_rare && less_rare > 0.0);
        assert_eq!(rarity(0, 4), 0.0);
        assert_eq!(rarity(5, 4), 0.0);
        let units = [
            Unit {
                literal: "#123".to_owned(),
                weight: rare,
                ids: vec![],
            },
            Unit {
                literal: "note".to_owned(),
                weight: less_rare,
                ids: vec![],
            },
        ];
        assert_eq!(matched_weight("NOTE for user#123", &units), less_rare);
        assert_eq!(matched_weight("note for (#123)", &units), rare + less_rare);
    }
}
