use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};
use libsql::Connection;

use super::{helpers::contains_literal_phrase, types::Memory};

const MAX_CHUNKS: usize = 16;
const BOUNDARY_RECHECK_ROWS: usize = 64;

pub(super) struct Experiment {
    gain: f64,
    whole: bool,
    reserve: bool,
    rrf: bool,
}

impl Experiment {
    pub(super) fn from_env() -> Result<Option<Self>> {
        let Some(value) = std::env::var_os("MEMLITE_SEARCH_EXPERIMENT") else {
            return Ok(None);
        };
        let value = value.to_string_lossy();
        let (mode, gain) = value.split_once(':').unwrap_or(("hybrid", &value));
        let rrf = mode == "hybrid" && gain == "rrf";
        let gain = if rrf { 1.0 } else { gain.parse::<f64>()? };
        ensure!((0.0..=1.0).contains(&gain), "invalid experiment gain");
        ensure!(
            matches!(mode, "hybrid" | "chunks" | "slot"),
            "invalid experiment mode"
        );
        Ok(Some(Self {
            gain,
            whole: mode != "chunks",
            reserve: mode == "slot",
            rrf,
        }))
    }

    pub(super) async fn lexicon(
        &self,
        conn: &Connection,
        query: &str,
        cap: usize,
    ) -> Result<Vec<Unit>> {
        if self.gain == 0.0 {
            return Ok(Vec::new());
        }
        let query = query.trim().to_ascii_lowercase();
        let units = query_units(&query, self.whole);
        if units.is_empty() {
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
        for (text, retry) in units {
            let mut literal = text;
            let mut ids = probe(conn, literal, &nul, cap, self.whole && text == query).await?;
            if ids.is_empty() && retry {
                let trimmed = literal.trim_matches(|ch: char| !ch.is_alphanumeric());
                if trimmed != literal && indexable(trimmed) {
                    literal = trimmed;
                    ids = probe(conn, literal, &nul, cap, false).await?;
                }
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
        lexicon.sort_by(|a, b| a.ids.len().cmp(&b.ids.len()));
        Ok(lexicon)
    }

    pub(super) fn rank(
        &self,
        candidates: Vec<(Memory, f64)>,
        vector_count: usize,
        units: &[Unit],
        limit: usize,
    ) -> Vec<(Memory, f64)> {
        let total = units.iter().map(|unit| unit.weight).sum::<f64>();
        let mut scored: Vec<_> = candidates
            .into_iter()
            .enumerate()
            .filter_map(|(index, (memory, distance))| {
                let cov = coverage(&memory.content, units, total);
                (index < vector_count || cov > 0.0).then_some((memory, distance, cov, index))
            })
            .collect();

        // Using cosine margins for fusion, except in the rank-only control
        let tie = |a: &(Memory, f64, f64, usize), b: &(Memory, f64, f64, usize)| {
            a.1.total_cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id))
        };
        if self.rrf && total > 0.0 {
            scored.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| tie(a, b)));
            let lexical: HashMap<_, _> = scored
                .iter()
                .take_while(|row| row.2 > 0.0)
                .enumerate()
                .map(|(rank, row)| (row.0.id, 1.0 / (61 + rank) as f64))
                .collect();
            let score = |row: &(Memory, f64, f64, usize)| {
                let semantic = if row.3 < vector_count {
                    1.0 / (61 + row.3) as f64
                } else {
                    0.0
                };
                semantic + lexical.get(&row.0.id).copied().unwrap_or(0.0)
            };
            scored.sort_by(|a, b| score(b).total_cmp(&score(a)).then_with(|| tie(a, b)));
        } else {
            let score = |row: &(Memory, f64, f64, usize)| row.1 * (1.0 - self.gain * row.2);
            scored.sort_by(|a, b| score(a).total_cmp(&score(b)).then_with(|| tie(a, b)));
        }

        // Reserving only the last top-three slot in the fallback arm
        if self.reserve
            && let Some(index) = scored.iter().position(|row| row.2 == 1.0)
        {
            let slot = limit.min(3) - 1;
            if index > slot {
                scored[slot..=index].rotate_right(1);
            }
        }
        scored
            .into_iter()
            .take(limit)
            .map(|(memory, distance, _, _)| (memory, distance))
            .collect()
    }
}

pub(super) struct Unit {
    literal: String,
    weight: f64,
    pub(super) ids: Vec<i64>,
}

fn indexable(text: &str) -> bool {
    text.chars().nth(2).is_some() && !text.contains('\0')
}

fn query_units(query: &str, whole: bool) -> Vec<(&str, bool)> {
    let chunks: Vec<_> = query.split_whitespace().take(MAX_CHUNKS + 1).collect();
    let mut units = Vec::new();
    if whole && !query.is_empty() {
        units.push((query, chunks.as_slice() == [query] && indexable(query)));
    }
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

fn coverage(content: &str, units: &[Unit], total: f64) -> f64 {
    if total == 0.0 {
        return 0.0;
    }
    let folded = content.to_ascii_lowercase();
    units
        .iter()
        .filter(|unit| contains_literal_phrase(&folded, &unit.literal))
        .map(|unit| unit.weight)
        .sum::<f64>()
        / total
}

async fn probe(
    conn: &Connection,
    unit: &str,
    nul: &[(i64, String)],
    cap: usize,
    whole: bool,
) -> Result<Vec<i64>> {
    let (sql, pattern) = if indexable(unit) {
        (
            "select rowid from memories_fts where memories_fts match ? limit ?",
            format!("\"{}\"", unit.replace('"', "\"\"")),
        )
    } else {
        (
            "select rowid from memories where instr(lower(content), ?) > 0 limit ?",
            unit.to_owned(),
        )
    };
    let mut rows = conn
        .query(sql, libsql::params![pattern.as_str(), cap as i64 + 1])
        .await?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().await? {
        ids.push(row.get(0)?);
    }
    // Rechecking an overflowing whole phrase for longer lookalikes such as --flags
    if whole && indexable(unit) && ids.len() > cap {
        let budget = cap + BOUNDARY_RECHECK_ROWS;
        let mut rows = conn
            .query(
                "select f.rowid, cast(m.content as blob) from memories_fts f
             cross join memories m on m.rowid = f.rowid
             where memories_fts match ? limit ?",
                libsql::params![pattern, budget as i64],
            )
            .await?;
        let mut verified = Vec::new();
        let mut checked = 0;
        while let Some(row) = rows.next().await? {
            checked += 1;
            let content = String::from_utf8(row.get(1)?)?.to_ascii_lowercase();
            if contains_literal_phrase(&content, unit) {
                verified.push(row.get(0)?);
                if verified.len() > cap {
                    return Ok(ids);
                }
            }
        }
        if checked < budget {
            ids = verified;
        }
    }
    if indexable(unit) && !nul.is_empty() && ids.len() <= cap {
        let seen: HashSet<_> = ids.iter().copied().collect();
        ids.extend(
            nul.iter()
                .filter(|(id, content)| !seen.contains(id) && content.contains(unit))
                .take(cap + 1 - ids.len())
                .map(|&(id, _)| id),
        );
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_keep_punctuation_and_bound_the_chunk_count() {
        assert_eq!(
            query_units("--flag #123 #123 at end?", true),
            [
                ("--flag #123 #123 at end?", false),
                ("--flag", true),
                ("#123", true),
                ("end?", true),
            ]
        );
        assert_eq!(query_units("cap?", true), [("cap?", true)]);
        assert_eq!(query_units("::", true), [("::", false)]);
        let long = "abc ".repeat(MAX_CHUNKS + 1);
        assert_eq!(query_units(long.trim(), true), [(long.trim(), false)]);
        assert!(query_units(long.trim(), false).is_empty());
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
            probe(&conn, "--flag", &[], 2, false).await.unwrap().len(),
            3
        );
        assert_eq!(probe(&conn, "--flag", &[], 2, true).await.unwrap(), [4]);
        assert_eq!(
            probe(&conn, "--flags", &[], 1, true).await.unwrap().len(),
            2
        );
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
        assert_eq!(
            coverage("NOTE for user#123", &units, rare + less_rare),
            less_rare / (rare + less_rare)
        );
        assert_eq!(coverage("note for (#123)", &units, rare + less_rare), 1.0);
        assert_eq!(coverage("note", &[], 0.0), 0.0);
    }
}
