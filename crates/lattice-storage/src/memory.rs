use fjall::{Database, Keyspace};
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::StorageError;

pub const MEMORY_SCOPES: &[&str] = &["global", "bundle", "repo", "seat", "run"];
/// Hard upper bounds on stored memory items to prevent embedded Fjall DoS bloat.
pub const MAX_MEMORY_TITLE_BYTES: usize = 512;
pub const MAX_MEMORY_CONTENT_BYTES: usize = 64 * 1024;
pub const MAX_MEMORY_SCOPE_KEY_BYTES: usize = 256;
pub const MAX_MEMORY_TAGS: usize = 32;
pub const MAX_MEMORY_TAG_BYTES: usize = 64;
pub const MAX_MEMORY_EMBEDDING_DIMS: usize = 4096;
pub const MAX_MEMORIES_PER_SCOPE: usize = 5_000;
/// Three canonical memory forms from `08_crosscutting_concepts.md §8.7`:
/// - `episodic`: timestamped run events, incidents, rejections, escalations, notable findings
/// - `semantic`: timeless facts about repos, architecture, endpoints, contracts, preferences
/// - `procedural`: repeatable operational rules & process heuristics that guide execution
pub const MEMORY_CATEGORIES: &[&str] = &["episodic", "semantic", "procedural"];
pub const MEMORY_TIERS: &[&str] = &["hot", "cold"];
/// Default inactivity threshold before a non-pinned `hot` memory demotes to `cold` (30 days).
pub const DEFAULT_HOT_TO_COLD_DAYS: u32 = 30;
/// Default inactivity threshold in `cold` before unused memories roll off permanently (60 days).
pub const DEFAULT_COLD_ROLLOFF_DAYS: u32 = 60;

pub fn normalize_memory_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hot" => Some("hot"),
        "cold" => Some("cold"),
        "all" => Some("all"),
        _ => None,
    }
}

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
    pub tier: String,
    pub last_accessed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_since: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

/// On-disk record stored inside Fjall's physically separated `memories_hot` and `memories_cold`
/// LSM keyspaces. Keeps optional dense embedding alongside the structured `MemoryRecord`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredMemory {
    pub record: MemoryRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchOutcome {
    pub memories: Vec<MemoryRecord>,
    /// Which tier satisfied the query: `"hot"`, `"cold"`, `"all"`, or `"none"`.
    pub tier_used: String,
    /// True if hot search missed (or cold was explicitly requested) and cold storage was queried.
    pub checked_cold: bool,
    /// True if cold storage was skipped (explicitly or after cold also yielded nothing relevant).
    pub skipped_cold: bool,
    /// Number of cold memories promoted back to `hot` due to being recalled.
    pub promoted_from_cold: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryMaintenanceReport {
    pub demoted_to_cold: usize,
    pub rolled_off_cold: usize,
    pub pruned_expired: usize,
    pub hot_count: usize,
    pub cold_count: usize,
    pub hot_to_cold_days: u32,
    pub cold_rolloff_days: u32,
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
    fn set_memory_pinned(
        &mut self,
        memory_id: &str,
        pinned: bool,
    ) -> Result<MemoryRecord, StorageError>;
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

pub(crate) fn tokenize_keywords(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "over", "under", "how",
        "what", "why", "when", "where", "who", "are", "was", "were", "have", "has", "had",
        "not", "but", "you", "your", "our", "all", "can", "will", "just", "should", "could",
    ];
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.len() >= 2 && !STOP.contains(&tok.as_str()) && !out.contains(&tok) {
            out.push(tok);
            if out.len() >= 24 {
                break;
            }
        }
    }
    out
}

/// Lightweight English stem normalization for pure-Rust BM25 matching (`tests` -> `test`, etc.).
fn light_stem(tok: &str) -> &str {
    if tok.len() > 4 {
        if let Some(s) = tok.strip_suffix("ing") {
            return s;
        }
        if let Some(s) = tok.strip_suffix("ed") {
            return s;
        }
        if let Some(s) = tok.strip_suffix("es") {
            return s;
        }
    }
    if tok.len() > 3
        && let Some(s) = tok.strip_suffix('s')
    {
        return s;
    }
    tok
}

fn term_matches_haystack(haystack_lower: &str, tok: &str) -> bool {
    if haystack_lower.contains(tok) {
        return true;
    }
    let stem = light_stem(tok);
    stem.len() >= 3 && haystack_lower.contains(stem)
}

/// Pure-Rust field-weighted BM25-inspired lexical relevance score in `[0.0, 1.0]`.
fn lexical_relevance(rec: &MemoryRecord, query_lower: &str, tokens: &[String]) -> f64 {
    if query_lower.is_empty() {
        return 0.0;
    }
    let title_l = rec.title.to_ascii_lowercase();
    let content_l = rec.content.to_ascii_lowercase();
    let tags_l = rec
        .tags
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");

    let mut raw = 0.0f64;
    if title_l.contains(query_lower) {
        raw += 3.5;
    } else if content_l.contains(query_lower) {
        raw += 2.0;
    }
    if !tokens.is_empty() {
        let mut matched_tokens = 0usize;
        for tok in tokens {
            let mut hit = false;
            if term_matches_haystack(&title_l, tok) {
                raw += 2.2;
                hit = true;
            }
            if term_matches_haystack(&tags_l, tok) {
                raw += 1.6;
                hit = true;
            }
            if term_matches_haystack(&content_l, tok) {
                raw += 1.0;
                hit = true;
            }
            if hit {
                matched_tokens += 1;
            }
        }
        if matched_tokens > 0 {
            let coverage = matched_tokens as f64 / tokens.len() as f64;
            raw += coverage * 1.5;
        }
    }
    if raw <= 0.0 {
        0.0
    } else {
        // BM25-style saturation into (0.0, 1.0]
        raw / (raw + 2.5)
    }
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

fn load_all_from_ks(ks: &Keyspace) -> Result<Vec<StoredMemory>, StorageError> {
    let mut out = Vec::new();
    for guard in ks.iter() {
        let val = guard.value()?;
        if let Ok(sm) = serde_json::from_slice::<StoredMemory>(&val) {
            out.push(sm);
        }
    }
    Ok(out)
}

fn matches_filters(
    rec: &MemoryRecord,
    scope: Option<&str>,
    scope_key: Option<&str>,
    norm_kind: Option<&str>,
) -> bool {
    if let Some(sc) = scope
        && rec.scope != sc
    {
        return false;
    }
    if let Some(sk) = scope_key
        && rec.scope_key != sk
    {
        return false;
    }
    if let Some(k) = norm_kind
        && rec.category != k
    {
        return false;
    }
    true
}

fn sort_memories_default(list: &mut [MemoryRecord]) {
    list.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.importance.cmp(&a.importance))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
}

/// Upserts a memory into the physical `memories_hot` LSM keyspace.
/// Deduplicates by `(scope, scope_key, LOWER(title))` across both `hot` and `cold`;
/// if found in `cold`, atomically promotes it back into `hot` via a cross-keyspace `WriteBatch`.
pub fn upsert_memory_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    mut input: MemoryInput,
) -> Result<MemoryRecord, StorageError> {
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
    if input.title.len() > MAX_MEMORY_TITLE_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "memory title exceeds maximum size of {MAX_MEMORY_TITLE_BYTES} bytes"
        )));
    }
    if input.content.len() > MAX_MEMORY_CONTENT_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "memory content exceeds maximum size of {MAX_MEMORY_CONTENT_BYTES} bytes"
        )));
    }
    input.scope_key = if input.scope == "global" {
        String::new()
    } else {
        input.scope_key.trim().to_string()
    };
    if input.scope_key.len() > MAX_MEMORY_SCOPE_KEY_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "memory scope_key exceeds maximum size of {MAX_MEMORY_SCOPE_KEY_BYTES} bytes"
        )));
    }
    if input.tags.len() > MAX_MEMORY_TAGS {
        return Err(StorageError::InvalidInput(format!(
            "memory tags count exceeds maximum of {MAX_MEMORY_TAGS}"
        )));
    }
    for tag in &input.tags {
        if tag.trim().len() > MAX_MEMORY_TAG_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "memory tag exceeds maximum size of {MAX_MEMORY_TAG_BYTES} bytes"
            )));
        }
    }
    if let Some(ref emb) = input.embedding {
        if emb.len() > MAX_MEMORY_EMBEDDING_DIMS {
            return Err(StorageError::InvalidInput(format!(
                "memory embedding exceeds maximum dimension of {MAX_MEMORY_EMBEDDING_DIMS}"
            )));
        }
        if emb.iter().any(|x| !x.is_finite()) {
            return Err(StorageError::InvalidInput(
                "memory embedding values must be finite".into(),
            ));
        }
    }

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

    let title_lower = input.title.to_ascii_lowercase();
    let mut existing: Option<(StoredMemory, bool)> = None; // (mem, was_in_cold)
    let mut scope_count = 0usize;

    for sm in load_all_from_ks(hot_ks)? {
        if sm.record.scope == input.scope && sm.record.scope_key == input.scope_key {
            scope_count += 1;
            if existing.is_none() && sm.record.title.to_ascii_lowercase() == title_lower {
                existing = Some((sm, false));
            }
        }
    }
    if existing.is_none() {
        for sm in load_all_from_ks(cold_ks)? {
            if sm.record.scope == input.scope && sm.record.scope_key == input.scope_key {
                scope_count += 1;
                if existing.is_none() && sm.record.title.to_ascii_lowercase() == title_lower {
                    existing = Some((sm, true));
                }
            }
        }
    }
    if existing.is_none() && scope_count >= MAX_MEMORIES_PER_SCOPE {
        return Err(StorageError::CapacityExceeded(format!(
            "memory scope '{}:{}' reached maximum capacity of {MAX_MEMORIES_PER_SCOPE} memories",
            input.scope, input.scope_key
        )));
    }

    let (stored, remove_from_cold) = if let Some((mut prev, was_cold)) = existing {
        prev.record.category = input.category;
        prev.record.content = input.content;
        prev.record.tags = input.tags;
        prev.record.importance = prev.record.importance.max(importance);
        if input.pinned {
            prev.record.pinned = true;
            prev.record.expires_at = None;
        } else if expires_at.is_some() && !prev.record.pinned {
            prev.record.expires_at = expires_at;
        }
        if input.source_run_id.is_some() {
            prev.record.source_run_id = input.source_run_id;
        }
        if input.source_bundle_id.is_some() {
            prev.record.source_bundle_id = input.source_bundle_id;
        }
        if input.embedding.is_some() {
            prev.embedding = input.embedding;
        }
        prev.record.tier = "hot".to_string();
        prev.record.cold_since = None;
        prev.record.last_accessed_at = ts.clone();
        prev.record.updated_at = ts;
        prev.record.score = None;
        (prev, was_cold)
    } else {
        let memory_id = format!("mem_{}", Uuid::now_v7().simple());
        let rec = MemoryRecord {
            memory_id,
            scope: input.scope,
            scope_key: input.scope_key,
            category: input.category,
            title: input.title,
            content: input.content,
            tags: input.tags,
            importance,
            pinned: input.pinned,
            source_run_id: input.source_run_id,
            source_bundle_id: input.source_bundle_id,
            access_count: 0,
            tier: "hot".to_string(),
            last_accessed_at: ts.clone(),
            cold_since: None,
            created_at: ts.clone(),
            updated_at: ts,
            expires_at,
            score: None,
        };
        (
            StoredMemory {
                record: rec,
                embedding: input.embedding,
            },
            false,
        )
    };

    let bytes = serde_json::to_vec(&stored)?;
    if remove_from_cold {
        let mut batch = db.batch();
        batch.remove(cold_ks, &stored.record.memory_id);
        batch.insert(hot_ks, &stored.record.memory_id, bytes);
        batch.commit()?;
    } else {
        hot_ks.insert(&stored.record.memory_id, bytes)?;
    }

    Ok(stored.record)
}

pub fn get_memory_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    memory_id: &str,
) -> Result<MemoryRecord, StorageError> {
    if let Some(bytes) = hot_ks.get(memory_id)? {
        let sm: StoredMemory = serde_json::from_slice(&bytes)?;
        return Ok(sm.record);
    }
    if let Some(bytes) = cold_ks.get(memory_id)? {
        let sm: StoredMemory = serde_json::from_slice(&bytes)?;
        return Ok(sm.record);
    }
    Err(StorageError::NotFound(format!("memory '{memory_id}'")))
}

pub fn memory_tier_counts_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
) -> Result<(usize, usize), StorageError> {
    Ok((hot_ks.len()?, cold_ks.len()?))
}

pub fn list_memories_by_tier_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    tier: Option<&str>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let norm_kind = kind.and_then(normalize_memory_kind);
    let norm_tier = tier.and_then(normalize_memory_tier);
    let mut out = Vec::new();

    if norm_tier != Some("cold") {
        for sm in load_all_from_ks(hot_ks)? {
            if matches_filters(&sm.record, scope, scope_key, norm_kind) {
                out.push(sm.record);
            }
        }
    }
    if norm_tier != Some("hot") {
        for sm in load_all_from_ks(cold_ks)? {
            if matches_filters(&sm.record, scope, scope_key, norm_kind) {
                out.push(sm.record);
            }
        }
    }

    sort_memories_default(&mut out);
    out.truncate(limit);
    Ok(out)
}

pub fn list_memories_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    list_memories_by_tier_ks(hot_ks, cold_ks, scope, scope_key, kind, None, limit)
}

/// Scores memories in a single physical LSM keyspace (`memories_hot` OR `memories_cold`).
/// When `query` is non-empty and no embedding is provided, requires genuine lexical relevance
/// (`lex > 0.0`) so nonexistent queries cleanly trigger empty/miss behavior.
fn search_single_keyspace(
    ks: &Keyspace,
    query: &str,
    scope: Option<&str>,
    scope_key: Option<&str>,
    norm_kind: Option<&str>,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<StoredMemory>, StorageError> {
    let trimmed = query.trim();
    let query_lower = trimmed.to_ascii_lowercase();
    let tokens = tokenize_keywords(trimmed);
    let now = now_rfc3339();

    let mut scored: Vec<(f64, StoredMemory)> = Vec::new();
    for mut sm in load_all_from_ks(ks)? {
        if !matches_filters(&sm.record, scope, scope_key, norm_kind) {
            continue;
        }
        // Skip expired non-pinned memories during search
        if !sm.record.pinned
            && let Some(ref exp) = sm.record.expires_at
            && exp <= &now
        {
            continue;
        }

        let lex = lexical_relevance(&sm.record, &query_lower, &tokens);
        let vec_sim = match (query_embedding, sm.embedding.as_deref()) {
            (Some(qe), Some(me)) => cosine_similarity(qe, me).max(0.0),
            _ => 0.0,
        };

        if !trimmed.is_empty() && lex <= 0.0 && vec_sim <= 0.15 {
            continue;
        }

        let recency = recency_score(&sm.record.updated_at, &sm.record.category);
        let imp = (sm.record.importance.clamp(1, 5) as f64) / 5.0;
        let pin_boost = if sm.record.pinned { 0.2 } else { 0.0 };
        let k_boost = kind_recall_boost(&sm.record.category);

        let total = if trimmed.is_empty() && query_embedding.is_none() {
            (0.45 * imp) + (0.35 * recency) + pin_boost + k_boost
        } else {
            (0.50 * lex) + (0.28 * vec_sim) + (0.12 * imp) + (0.10 * recency) + pin_boost + k_boost
        };

        sm.record.score = Some((total * 1000.0).round() / 1000.0);
        scored.push((total, sm));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.record.updated_at.cmp(&a.1.record.updated_at))
    });
    scored.truncate(limit);
    Ok(scored.into_iter().map(|(_, sm)| sm).collect())
}

/// Touch recalled hot memories (bump `access_count` and refresh `last_accessed_at`).
fn touch_hot_memories(
    db: &Database,
    hot_ks: &Keyspace,
    hits: &mut [StoredMemory],
) -> Result<(), StorageError> {
    if hits.is_empty() {
        return Ok(());
    }
    let ts = now_rfc3339();
    let mut batch = db.batch();
    for sm in hits.iter_mut() {
        sm.record.access_count += 1;
        sm.record.last_accessed_at = ts.clone();
        let mut to_store = sm.clone();
        to_store.record.score = None;
        batch.insert(hot_ks, &sm.record.memory_id, serde_json::to_vec(&to_store)?);
    }
    batch.commit()?;
    Ok(())
}

/// Atomically promote recalled cold memories from `memories_cold` -> `memories_hot` via `WriteBatch`.
fn promote_cold_memories(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    hits: &mut [StoredMemory],
) -> Result<usize, StorageError> {
    if hits.is_empty() {
        return Ok(0);
    }
    let ts = now_rfc3339();
    let mut batch = db.batch();
    for sm in hits.iter_mut() {
        sm.record.tier = "hot".to_string();
        sm.record.cold_since = None;
        sm.record.access_count += 1;
        sm.record.last_accessed_at = ts.clone();
        let mut to_store = sm.clone();
        to_store.record.score = None;
        batch.remove(cold_ks, &sm.record.memory_id);
        batch.insert(hot_ks, &sm.record.memory_id, serde_json::to_vec(&to_store)?);
    }
    batch.commit()?;
    Ok(hits.len())
}

/// Tiered Hot -> Cold memory search over physically separate Fjall LSM keyspaces:
/// 1. Searches `memories_hot` first (NEVER reads `memories_cold` SSTables when hot matches).
/// 2. ONLY if hot search completely misses (0 matches) and `allow_cold_fallback` is true,
///    checks `memories_cold`.
/// 3. Any cold memories found are atomically promoted back to `memories_hot`.
/// 4. If cold also has nothing relevant (or `allow_cold_fallback == false`), sets `skipped_cold = true`.
#[allow(clippy::too_many_arguments)]
pub fn search_memories_tiered_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    query: &str,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    tier_filter: Option<&str>,
    allow_cold_fallback: bool,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<MemorySearchOutcome, StorageError> {
    let norm_kind = kind.and_then(normalize_memory_kind);
    let norm_tier = tier_filter.and_then(normalize_memory_tier);

    // Explicit `tier=cold` request
    if norm_tier == Some("cold") {
        let mut cold_hits = search_single_keyspace(
            cold_ks,
            query,
            scope,
            scope_key,
            norm_kind,
            query_embedding,
            limit,
        )?;
        let promoted = promote_cold_memories(db, hot_ks, cold_ks, &mut cold_hits)?;
        let empty = cold_hits.is_empty();
        return Ok(MemorySearchOutcome {
            memories: cold_hits.into_iter().map(|s| s.record).collect(),
            tier_used: if empty { "none" } else { "cold" }.to_string(),
            checked_cold: true,
            skipped_cold: empty,
            promoted_from_cold: promoted,
        });
    }

    // Explicit `tier=all` request
    if norm_tier == Some("all") {
        let mut hot_hits = search_single_keyspace(
            hot_ks,
            query,
            scope,
            scope_key,
            norm_kind,
            query_embedding,
            limit,
        )?;
        let mut cold_hits = search_single_keyspace(
            cold_ks,
            query,
            scope,
            scope_key,
            norm_kind,
            query_embedding,
            limit,
        )?;
        touch_hot_memories(db, hot_ks, &mut hot_hits)?;
        let promoted = promote_cold_memories(db, hot_ks, cold_ks, &mut cold_hits)?;
        let mut combined: Vec<MemoryRecord> = hot_hits
            .into_iter()
            .chain(cold_hits)
            .map(|s| s.record)
            .collect();
        combined.sort_by(|a, b| {
            b.score
                .unwrap_or(0.0)
                .partial_cmp(&a.score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        combined.truncate(limit);
        let empty = combined.is_empty();
        return Ok(MemorySearchOutcome {
            memories: combined,
            tier_used: if empty { "none" } else { "all" }.to_string(),
            checked_cold: true,
            skipped_cold: empty,
            promoted_from_cold: promoted,
        });
    }

    // Default (or explicit `tier=hot`): check HOT keyspace first!
    let mut hot_hits = search_single_keyspace(
        hot_ks,
        query,
        scope,
        scope_key,
        norm_kind,
        query_embedding,
        limit,
    )?;
    if !hot_hits.is_empty() {
        touch_hot_memories(db, hot_ks, &mut hot_hits)?;
        return Ok(MemorySearchOutcome {
            memories: hot_hits.into_iter().map(|s| s.record).collect(),
            tier_used: "hot".to_string(),
            checked_cold: false,
            skipped_cold: false,
            promoted_from_cold: 0,
        });
    }

    // Hot search missed completely.
    if norm_tier == Some("hot") || !allow_cold_fallback {
        return Ok(MemorySearchOutcome {
            memories: Vec::new(),
            tier_used: "none".to_string(),
            checked_cold: false,
            skipped_cold: true,
            promoted_from_cold: 0,
        });
    }

    // Fallback to physical `memories_cold` LSM keyspace ONLY on full hot miss.
    let mut cold_hits = search_single_keyspace(
        cold_ks,
        query,
        scope,
        scope_key,
        norm_kind,
        query_embedding,
        limit,
    )?;
    if cold_hits.is_empty() {
        return Ok(MemorySearchOutcome {
            memories: Vec::new(),
            tier_used: "none".to_string(),
            checked_cold: true,
            skipped_cold: true,
            promoted_from_cold: 0,
        });
    }

    let promoted = promote_cold_memories(db, hot_ks, cold_ks, &mut cold_hits)?;
    Ok(MemorySearchOutcome {
        memories: cold_hits.into_iter().map(|s| s.record).collect(),
        tier_used: "cold".to_string(),
        checked_cold: true,
        skipped_cold: false,
        promoted_from_cold: promoted,
    })
}

/// Read-only search helper (used by `MemoryStore::search_memories`); searches hot first,
/// falling back to cold read-only on hot miss without mutating tiers.
#[allow(clippy::too_many_arguments)]
pub fn search_memories_readonly_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    query: &str,
    scope: Option<&str>,
    scope_key: Option<&str>,
    kind: Option<&str>,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let norm_kind = kind.and_then(normalize_memory_kind);
    let hot = search_single_keyspace(
        hot_ks,
        query,
        scope,
        scope_key,
        norm_kind,
        query_embedding,
        limit,
    )?;
    if !hot.is_empty() {
        return Ok(hot.into_iter().map(|s| s.record).collect());
    }
    let cold = search_single_keyspace(
        cold_ks,
        query,
        scope,
        scope_key,
        norm_kind,
        query_embedding,
        limit,
    )?;
    Ok(cold.into_iter().map(|s| s.record).collect())
}

/// Scope-layered recall for step execution (`repo > bundle > global`):
/// Checks HOT across all scopes first; only falls back to COLD if HOT yields 0 matches across
/// all scopes (promoting recalled cold items back to HOT).
pub fn recall_for_step_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    repo: Option<&str>,
    bundle_id: Option<&str>,
    query_text: &str,
    query_embedding: Option<&[f32]>,
    limit: usize,
) -> Result<Vec<MemoryRecord>, StorageError> {
    let mut merged: Vec<(f64, StoredMemory)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let scopes: Vec<(&str, Option<&str>, f64)> = [
        repo.map(|r| ("repo", Some(r), 0.25)),
        bundle_id.map(|b| ("bundle", Some(b), 0.15)),
        Some(("global", Some(""), 0.0)),
    ]
    .into_iter()
    .flatten()
    .collect();

    let collect_from = |ks: &Keyspace,
                        merged: &mut Vec<(f64, StoredMemory)>,
                        seen: &mut std::collections::HashSet<String>|
     -> Result<(), StorageError> {
        for &(sc, sk, boost) in &scopes {
            let hits = search_single_keyspace(
                ks,
                query_text,
                Some(sc),
                sk,
                None,
                query_embedding,
                limit,
            )?;
            for mut sm in hits {
                if seen.insert(sm.record.memory_id.clone()) {
                    let s = sm.record.score.unwrap_or(0.0) + boost;
                    sm.record.score = Some((s * 1000.0).round() / 1000.0);
                    merged.push((s, sm));
                }
            }
        }
        Ok(())
    };

    // Pass 1: HOT keyspace across repo/bundle/global
    collect_from(hot_ks, &mut merged, &mut seen)?;
    if !merged.is_empty() {
        merged.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        merged.truncate(limit);
        let mut hits: Vec<StoredMemory> = merged.into_iter().map(|(_, s)| s).collect();
        touch_hot_memories(db, hot_ks, &mut hits)?;
        return Ok(hits.into_iter().map(|s| s.record).collect());
    }

    // Pass 2: COLD fallback ONLY on complete HOT miss across all scopes
    collect_from(cold_ks, &mut merged, &mut seen)?;
    if merged.is_empty() {
        return Ok(Vec::new());
    }
    merged.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    merged.truncate(limit);
    let mut hits: Vec<StoredMemory> = merged.into_iter().map(|(_, s)| s).collect();
    promote_cold_memories(db, hot_ks, cold_ks, &mut hits)?;
    Ok(hits.into_iter().map(|s| s.record).collect())
}

pub fn set_memory_pinned_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    memory_id: &str,
    pinned: bool,
) -> Result<MemoryRecord, StorageError> {
    let ts = now_rfc3339();
    if let Some(bytes) = hot_ks.get(memory_id)? {
        let mut sm: StoredMemory = serde_json::from_slice(&bytes)?;
        sm.record.pinned = pinned;
        if pinned {
            sm.record.expires_at = None;
        }
        sm.record.updated_at = ts;
        hot_ks.insert(memory_id, serde_json::to_vec(&sm)?)?;
        return Ok(sm.record);
    }
    if let Some(bytes) = cold_ks.get(memory_id)? {
        let mut sm: StoredMemory = serde_json::from_slice(&bytes)?;
        sm.record.pinned = pinned;
        sm.record.updated_at = ts.clone();
        if pinned {
            // Pinning a cold memory promotes it back to hot & removes expiration
            sm.record.expires_at = None;
            sm.record.tier = "hot".to_string();
            sm.record.cold_since = None;
            sm.record.last_accessed_at = ts;
            let mut batch = db.batch();
            batch.remove(cold_ks, memory_id);
            batch.insert(hot_ks, memory_id, serde_json::to_vec(&sm)?);
            batch.commit()?;
        } else {
            cold_ks.insert(memory_id, serde_json::to_vec(&sm)?)?;
        }
        return Ok(sm.record);
    }
    Err(StorageError::NotFound(format!("memory '{memory_id}'")))
}

pub fn delete_memory_ks(
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    memory_id: &str,
) -> Result<bool, StorageError> {
    let mut deleted = false;
    if hot_ks.contains_key(memory_id)? {
        hot_ks.remove(memory_id)?;
        deleted = true;
    }
    if cold_ks.contains_key(memory_id)? {
        cold_ks.remove(memory_id)?;
        deleted = true;
    }
    Ok(deleted)
}

pub fn prune_expired_memories_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
) -> Result<usize, StorageError> {
    let now = now_rfc3339();
    let mut batch = db.batch();
    let mut pruned = 0usize;
    for sm in load_all_from_ks(hot_ks)? {
        if !sm.record.pinned
            && sm
                .record
                .expires_at
                .as_deref()
                .is_some_and(|e| e <= now.as_str())
        {
            batch.remove(hot_ks, &sm.record.memory_id);
            pruned += 1;
        }
    }
    for sm in load_all_from_ks(cold_ks)? {
        if !sm.record.pinned
            && sm
                .record
                .expires_at
                .as_deref()
                .is_some_and(|e| e <= now.as_str())
        {
            batch.remove(cold_ks, &sm.record.memory_id);
            pruned += 1;
        }
    }
    if pruned > 0 {
        batch.commit()?;
    }
    Ok(pruned)
}

/// Bounded hot->cold demotion + unused cold roll-off + expired pruning across Fjall's
/// separate `memories_hot` and `memories_cold` LSM keyspaces:
/// 1. Non-pinned expired memories in either tier are pruned.
/// 2. Non-pinned `hot` memories untouched for `>= hot_to_cold_days` (default 30d) are atomically
///    moved from `memories_hot` -> `memories_cold` so they never bloat hot searches.
/// 3. Non-pinned `cold` memories untouched in `memories_cold` for `>= cold_rolloff_days` (default 60d)
///    are deleted in bounded batches (`batch_limit`) so Fjall background compaction reclaims disk space.
pub fn maintain_memory_tiers_ks(
    db: &Database,
    hot_ks: &Keyspace,
    cold_ks: &Keyspace,
    hot_to_cold_days: u32,
    cold_rolloff_days: u32,
    batch_limit: usize,
) -> Result<MemoryMaintenanceReport, StorageError> {
    let now_dt = UtcDateTime::now();
    let now = now_dt.to_rfc3339();
    let hot_cutoff = now_dt
        .checked_add_days(-(hot_to_cold_days as i64))
        .unwrap_or(now_dt)
        .to_rfc3339();
    let cold_cutoff = now_dt
        .checked_add_days(-(cold_rolloff_days as i64))
        .unwrap_or(now_dt)
        .to_rfc3339();

    let cap = batch_limit.max(1);
    let mut batch = db.batch();
    let mut pruned_expired = 0usize;
    let mut demoted_to_cold = 0usize;
    let mut rolled_off_cold = 0usize;

    // 1. Scan `memories_hot`: prune expired, demote >hot_to_cold_days unused to `memories_cold`
    for mut sm in load_all_from_ks(hot_ks)? {
        if sm.record.pinned {
            continue;
        }
        if sm
            .record
            .expires_at
            .as_deref()
            .is_some_and(|e| e <= now.as_str())
        {
            batch.remove(hot_ks, &sm.record.memory_id);
            pruned_expired += 1;
            continue;
        }
        let last_touch = if sm.record.last_accessed_at.is_empty() {
            sm.record.updated_at.as_str()
        } else {
            sm.record.last_accessed_at.as_str()
        };
        if demoted_to_cold < cap && last_touch <= hot_cutoff.as_str() {
            sm.record.tier = "cold".to_string();
            sm.record.cold_since = Some(now.clone());
            sm.record.score = None;
            batch.remove(hot_ks, &sm.record.memory_id);
            batch.insert(cold_ks, &sm.record.memory_id, serde_json::to_vec(&sm)?);
            demoted_to_cold += 1;
        }
    }

    // 2. Scan `memories_cold`: prune expired, roll off >cold_rolloff_days unused permanently
    for sm in load_all_from_ks(cold_ks)? {
        if sm.record.pinned {
            continue;
        }
        if sm
            .record
            .expires_at
            .as_deref()
            .is_some_and(|e| e <= now.as_str())
        {
            batch.remove(cold_ks, &sm.record.memory_id);
            pruned_expired += 1;
            continue;
        }
        let cold_ts = sm
            .record
            .cold_since
            .as_deref()
            .unwrap_or(sm.record.last_accessed_at.as_str());
        if rolled_off_cold < cap && cold_ts <= cold_cutoff.as_str() {
            batch.remove(cold_ks, &sm.record.memory_id);
            rolled_off_cold += 1;
        }
    }

    if pruned_expired > 0 || demoted_to_cold > 0 || rolled_off_cold > 0 {
        batch.commit()?;
    }

    let (hot_count, cold_count) = memory_tier_counts_ks(hot_ks, cold_ks)?;
    Ok(MemoryMaintenanceReport {
        demoted_to_cold,
        rolled_off_cold,
        pruned_expired,
        hot_count,
        cold_count,
        hot_to_cold_days,
        cold_rolloff_days,
    })
}

pub fn memory_to_json(m: &MemoryRecord) -> Value {
    json!(m)
}
