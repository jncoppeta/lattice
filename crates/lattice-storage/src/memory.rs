use lattice_core::utc::UtcDateTime;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::StorageError;

pub const MEMORY_SCOPES: &[&str] = &["global", "bundle", "repo"];
/// Three canonical memory forms from `08_crosscutting_concepts.md §8.7`:
/// - `episodic`: timestamped run events, incidents, rejections, escalations, notable findings
/// - `semantic`: timeless facts about repos, architecture, endpoints, contracts, preferences
/// - `procedural`: repeatable operational rules & process heuristics that guide execution
pub const MEMORY_CATEGORIES: &[&str] = &["episodic", "semantic", "procedural"];

pub fn normalize_memory_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "episodic" | "incident" | "event" => Some("episodic"),
        "semantic" | "fact" | "convention" | "preference" | "knowledge" => Some("semantic"),
        "procedural" | "lesson" | "heuristic" | "rule" | "process" => Some("procedural"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub memory_id: String,
    pub scope: String,
    pub scope_key: String,
    pub category: String,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub importance: i64,
    pub pinned: bool,
    pub source_run_id: Option<String>,
    pub source_bundle_id: Option<String>,
    pub access_count: i64,
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryInput {
    pub scope: String,
    #[serde(default)]
    pub scope_key: String,
    #[serde(default)]
    pub category: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub importance: Option<i64>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub source_run_id: Option<String>,
    #[serde(default)]
    pub source_bundle_id: Option<String>,
    #[serde(default)]
    pub embedding: Option<Vec<f32>>,
    #[serde(default)]
    pub retention_days: Option<u32>,
}

/// Optional semantic memory backend trait (`ADR-0007`, `CON-10`, `AT-08`).
/// Core execution and crash recovery never depend on this trait being active.
pub trait MemoryStore {
    fn upsert_memory(&mut self, input: MemoryInput) -> Result<MemoryRecord, StorageError>;
    fn list_memories(
        &self,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError>;
    fn search_memories(
        &self,
        query: &str,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError>;
    fn recall_for_step(
        &mut self,
        repo: Option<&str>,
        bundle_id: Option<&str>,
        query_text: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError>;
    fn set_memory_pinned(&mut self, memory_id: &str, pinned: bool) -> Result<MemoryRecord, StorageError>;
    fn delete_memory(&mut self, memory_id: &str) -> Result<bool, StorageError>;
    fn prune_expired_memories(&mut self) -> Result<usize, StorageError>;
}

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

fn row_to_memory(r: &rusqlite::Row<'_>) -> rusqlite::Result<(MemoryRecord, Option<Vec<f32>>)> {
    let tags_str: String = r.get(6)?;
    let tags: Vec<String> = serde_json::from_str(&tags_str).unwrap_or_default();
    let emb_str: Option<String> = r.get(11)?;
    let emb: Option<Vec<f32>> = emb_str.and_then(|s| serde_json::from_str(&s).ok());
    let rec = MemoryRecord {
        memory_id: r.get(0)?,
        scope: r.get(1)?,
        scope_key: r.get(2)?,
        category: r.get(3)?,
        title: r.get(4)?,
        content: r.get(5)?,
        tags,
        importance: r.get(7)?,
        pinned: r.get::<_, i64>(8)? != 0,
        source_run_id: r.get(9)?,
        source_bundle_id: r.get(10)?,
        access_count: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        expires_at: r.get(15)?,
        score: None,
    };
    Ok((rec, emb))
}

fn tokenize_keywords(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.len() >= 3 && !out.contains(&tok) {
            out.push(tok);
            if out.len() >= 18 {
                break;
            }
        }
    }
    out
}

fn recency_score(updated_at: &str, kind: &str) -> f64 {
    let Some(dt) = UtcDateTime::parse_rfc3339(updated_at) else {
        return 0.5;
    };
    let age_days = UtcDateTime::now().whole_hours_since(dt).max(0) as f64 / 24.0;
    // Episodic decays faster (14d half-life); semantic (90d) and procedural (180d) persist longer
    let half_life = match kind {
        "episodic" => 14.0,
        "procedural" => 180.0,
        _ => 90.0,
    };
    1.0 / (1.0 + (age_days / half_life))
}

fn kind_recall_boost(kind: &str) -> f64 {
    match kind {
        "procedural" => 0.15,
        "semantic" => 0.08,
        _ => 0.0,
    }
}

pub fn upsert_memory_conn(conn: &Connection, mut input: MemoryInput) -> Result<MemoryRecord, StorageError> {
    input.scope = input.scope.trim().to_ascii_lowercase();
    if input.scope.is_empty() {
        input.scope = "global".to_string();
    }
    if !MEMORY_SCOPES.contains(&input.scope.as_str()) {
        return Err(StorageError::Conflict(format!(
            "invalid memory scope '{}'; expected one of {:?}",
            input.scope, MEMORY_SCOPES
        )));
    }
    input.category = match normalize_memory_kind(&input.category) {
        Some(k) => k.to_string(),
        None => {
            return Err(StorageError::Conflict(format!(
                "invalid memory kind '{}'; expected one of {:?}",
                input.category, MEMORY_CATEGORIES
            )));
        }
    };
    input.title = input.title.trim().to_string();
    input.content = input.content.trim().to_string();
    if input.title.is_empty() || input.content.is_empty() {
        return Err(StorageError::Conflict(
            "memory title and content cannot be empty".into(),
        ));
    }
    input.scope_key = if input.scope == "global" {
        String::new()
    } else {
        input.scope_key.trim().to_string()
    };

    let importance = input.importance.unwrap_or(3).clamp(1, 5);
    let ts = now_rfc3339();
    let expires_at = if input.pinned {
        None
    } else {
        match input.retention_days {
            Some(0) => None,
            Some(days) => Some(
                UtcDateTime::now()
                    .checked_add_days(days as i64)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(now_rfc3339),
            ),
            None => None,
        }
    };
    let tags_json = serde_json::to_string(&input.tags)?;
    let emb_json = input
        .embedding
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;

    // Deduplicate by (scope, scope_key, LOWER(title)) -> update existing in place!
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT memory_id FROM semantic_memories
             WHERE scope = ?1 AND scope_key = ?2 AND LOWER(title) = LOWER(?3)
             LIMIT 1",
            params![input.scope, input.scope_key, input.title],
            |r| r.get(0),
        )
        .optional()?;

    let memory_id = if let Some(eid) = existing_id {
        conn.execute(
            "UPDATE semantic_memories
             SET category = ?2, content = ?3, tags_json = ?4, importance = MAX(importance, ?5),
                 pinned = CASE WHEN ?6 = 1 THEN 1 ELSE pinned END,
                 source_run_id = COALESCE(?7, source_run_id),
                 source_bundle_id = COALESCE(?8, source_bundle_id),
                 embedding_json = COALESCE(?9, embedding_json),
                 updated_at = ?10,
                 expires_at = CASE WHEN pinned = 1 OR ?6 = 1 THEN NULL ELSE ?11 END
             WHERE memory_id = ?1",
            params![
                eid,
                input.category,
                input.content,
                tags_json,
                importance,
                if input.pinned { 1i64 } else { 0i64 },
                input.source_run_id,
                input.source_bundle_id,
                emb_json,
                ts,
                expires_at,
            ],
        )?;
        eid
    } else {
        let mid = format!("mem_{}", Uuid::now_v7().simple());
        conn.execute(
            "INSERT INTO semantic_memories
             (memory_id, scope, scope_key, category, title, content, tags_json, importance, pinned,
              source_run_id, source_bundle_id, embedding_json, access_count, created_at, updated_at, expires_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,0,?13,?13,?14)",
            params![
                mid,
                input.scope,
                input.scope_key,
                input.category,
                input.title,
                input.content,
                tags_json,
                importance,
                if input.pinned { 1i64 } else { 0i64 },
                input.source_run_id,
                input.source_bundle_id,
                emb_json,
                ts,
                expires_at,
            ],
        )?;
        mid
    };

    get_memory_conn(conn, &memory_id)
}

pub fn get_memory_conn(conn: &Connection, memory_id: &str) -> Result<MemoryRecord, StorageError> {
    conn.query_row(
        "SELECT memory_id, scope, scope_key, category, title, content, tags_json, importance, pinned,
                source_run_id, source_bundle_id, embedding_json, access_count, created_at, updated_at, expires_at
         FROM semantic_memories WHERE memory_id = ?1",
        params![memory_id],
        |r| Ok(row_to_memory(r)?.0),
    )
    .optional()?
    .ok_or_else(|| StorageError::NotFound(format!("memory '{memory_id}'")))
}

pub fn list_memories_conn(
    conn: &Connection,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let lim = limit.clamp(1, 500) as i64;
    let now = now_rfc3339();
    let norm_kind = kind.and_then(normalize_memory_kind);
    let mut stmt = conn.prepare(
        "SELECT memory_id, scope, scope_key, category, title, content, tags_json, importance, pinned,
                source_run_id, source_bundle_id, embedding_json, access_count, created_at, updated_at, expires_at
         FROM semantic_memories
         WHERE (?1 IS NULL OR scope = ?1)
           AND (?2 IS NULL OR scope_key = ?2)
           AND (?3 IS NULL OR category = ?3)
           AND (pinned = 1 OR expires_at IS NULL OR expires_at > ?4)
         ORDER BY pinned DESC, importance DESC, updated_at DESC
         LIMIT ?5",
    )?;
    let rows = stmt.query_map(params![scope, scope_key, norm_kind, now, lim], |r| {
        Ok(row_to_memory(r)?.0)
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Hybrid retrieval: combines SQLite FTS5 BM25 keyword rank + optional cosine vector similarity
/// + importance + per-kind recency decay (`episodic` / `semantic` / `procedural`) + pinned boost.
pub fn search_memories_conn(
    conn: &Connection,
    query: &str,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let lim = limit.clamp(1, 200);
    let q_trim = query.trim();
    if q_trim.is_empty() && query_embedding.is_none() {
        return list_memories_conn(conn, scope, scope_key, kind, lim);
    }

    let now = now_rfc3339();
    let norm_kind = kind.and_then(normalize_memory_kind);
    let tokens = tokenize_keywords(q_trim);

    // 1. Collect FTS5 BM25 matches (safe OR-joined quoted terms)
    let mut fts_ranks: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    if !tokens.is_empty() {
        let fts_expr = tokens
            .iter()
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        if let Ok(mut stmt) = conn.prepare(
            "SELECT m.memory_id, bm25(semantic_memories_fts) AS rank
             FROM semantic_memories_fts f
             JOIN semantic_memories m ON m.rowid = f.rowid
             WHERE semantic_memories_fts MATCH ?1
               AND (?2 IS NULL OR m.scope = ?2)
               AND (?3 IS NULL OR m.scope_key = ?3)
               AND (?4 IS NULL OR m.category = ?4)
               AND (m.pinned = 1 OR m.expires_at IS NULL OR m.expires_at > ?5)
             ORDER BY rank
             LIMIT 120",
        ) && let Ok(rows) =
            stmt.query_map(params![fts_expr, scope, scope_key, norm_kind, now], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            })
        {
            for (rank_pos, item) in rows.flatten().enumerate() {
                let rrf = 1.0 / (10.0 + rank_pos as f64);
                fts_ranks.insert(item.0, rrf * 10.0);
            }
        }
    }

    // 2. Load candidate memories in scope for hybrid scoring (FTS + vector + substring + recency)
    let mut stmt = conn.prepare(
        "SELECT memory_id, scope, scope_key, category, title, content, tags_json, importance, pinned,
                source_run_id, source_bundle_id, embedding_json, access_count, created_at, updated_at, expires_at
         FROM semantic_memories
         WHERE (?1 IS NULL OR scope = ?1)
           AND (?2 IS NULL OR scope_key = ?2)
           AND (?3 IS NULL OR category = ?3)
           AND (pinned = 1 OR expires_at IS NULL OR expires_at > ?4)
         ORDER BY pinned DESC, updated_at DESC
         LIMIT 400",
    )?;
    let all_rows: Vec<(MemoryRecord, Option<Vec<f32>>)> = stmt
        .query_map(params![scope, scope_key, norm_kind, now], row_to_memory)?
        .collect::<Result<Vec<_>, _>>()?;

    let q_lower = q_trim.to_ascii_lowercase();
    let mut scored: Vec<MemoryRecord> = Vec::new();
    for (mut rec, emb) in all_rows {
        let fts_s = fts_ranks.get(&rec.memory_id).copied().unwrap_or(0.0);
        let vec_s = match (query_embedding, emb.as_deref()) {
            (Some(qe), Some(me)) => cosine_similarity(qe, me).max(0.0),
            _ => 0.0,
        };
        let hay = format!(
            "{} {} {}",
            rec.title.to_ascii_lowercase(),
            rec.content.to_ascii_lowercase(),
            rec.tags.join(" ").to_ascii_lowercase()
        );
        let substr_s = if !q_lower.is_empty() && hay.contains(&q_lower) {
            0.55
        } else if !tokens.is_empty() {
            let hits = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
            (hits as f64 / tokens.len() as f64) * 0.45
        } else {
            0.0
        };

        let lexical_or_vec = fts_s + vec_s + substr_s;
        if !q_trim.is_empty() && lexical_or_vec <= 0.01 && !rec.pinned {
            continue;
        }
        let imp_s = (rec.importance as f64 / 5.0) * 0.25;
        let rec_s = recency_score(&rec.updated_at, &rec.category) * 0.15;
        let pin_s = if rec.pinned { 0.20 } else { 0.0 };
        let kind_s = kind_recall_boost(&rec.category);
        let total = (fts_s * 0.55) + (vec_s * 0.70) + substr_s + imp_s + rec_s + pin_s + kind_s;
        rec.score = Some((total * 1000.0).round() / 1000.0);
        scored.push(rec);
    }

    scored.sort_by(|a, b| {
        b.score
            .unwrap_or(0.0)
            .partial_cmp(&a.score.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    scored.truncate(lim);
    Ok(scored)
}

/// Recalls the top-K relevant memories across `repo` + `bundle` + `global` scopes for an agent step,
/// incrementing `access_count` on recalled rows.
pub fn recall_for_step_conn(
    conn: &Connection,
    repo: Option<&str>,
    bundle_id: Option<&str>,
    query_text: &str,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let mut combined: Vec<MemoryRecord> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let scopes: Vec<(&str, Option<&str>, f64)> = [
        repo.map(|r| ("repo", Some(r), 0.15)),
        bundle_id.map(|b| ("bundle", Some(b), 0.10)),
        Some(("global", None, 0.0)),
    ]
    .into_iter()
    .flatten()
    .collect();

    for (sc, sk, boost) in scopes {
        let mut hits =
            search_memories_conn(conn, query_text, Some(sc), sk, None, query_embedding, limit)?;
        for mut h in hits.drain(..) {
            if seen.insert(h.memory_id.clone()) {
                h.score = Some(h.score.unwrap_or(0.0) + boost);
                combined.push(h);
            }
        }
    }

    combined.sort_by(|a, b| {
        b.score
            .unwrap_or(0.0)
            .partial_cmp(&a.score.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    combined.truncate(limit.clamp(1, 20));

    for m in &combined {
        let _ = conn.execute(
            "UPDATE semantic_memories SET access_count = access_count + 1 WHERE memory_id = ?1",
            params![m.memory_id],
        );
    }
    Ok(combined)
}

pub fn set_memory_pinned_conn(
    conn: &Connection,
    memory_id: &str,
    pinned: bool,
) -> Result<MemoryRecord, StorageError> {
    let changed = conn.execute(
        "UPDATE semantic_memories
         SET pinned = ?2,
             expires_at = CASE WHEN ?2 = 1 THEN NULL ELSE expires_at END,
             updated_at = ?3
         WHERE memory_id = ?1",
        params![memory_id, if pinned { 1i64 } else { 0i64 }, now_rfc3339()],
    )?;
    if changed == 0 {
        return Err(StorageError::NotFound(format!("memory '{memory_id}'")));
    }
    get_memory_conn(conn, memory_id)
}

pub fn delete_memory_conn(conn: &Connection, memory_id: &str) -> Result<bool, StorageError> {
    let changed = conn.execute(
        "DELETE FROM semantic_memories WHERE memory_id = ?1",
        params![memory_id],
    )?;
    Ok(changed > 0)
}

pub fn prune_expired_memories_conn(conn: &Connection) -> Result<usize, StorageError> {
    let now = now_rfc3339();
    let changed = conn.execute(
        "DELETE FROM semantic_memories WHERE pinned = 0 AND expires_at IS NOT NULL AND expires_at <= ?1",
        params![now],
    )?;
    Ok(changed)
}

pub fn memory_to_json(m: &MemoryRecord) -> Value {
    json!(m)
}
