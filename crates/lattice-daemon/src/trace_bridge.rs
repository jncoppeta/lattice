use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use lattice_core::sha256_hex;
use lattice_pty::PtyManager;
use lattice_runtime::{EvalRunner, LiveTraceEvalSnapshot};
use lattice_storage::Storage;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const LATTICE_HOOK_MARKER: &str = "trace ingest --harness";

#[derive(Debug, Clone)]
struct ActiveTurn {
    trace_id: String,
    root_span_id: String,
    started_at: Instant,
    prompt: Option<String>,
    conversation_id: Option<String>,
}

#[derive(Debug, Clone)]
struct ActiveTool {
    trace_id: String,
    tool_span_id: String,
    parent_span_id: Option<String>,
    started_at: Instant,
    tool_input: Option<Value>,
}

#[derive(Default)]
pub struct TraceBridgeRuntime {
    pub ingest_bound: Mutex<Option<String>>,
    pub forwarded_count: AtomicU64,
    pub failed_count: AtomicU64,
    pub last_export_error: Mutex<Option<String>>,
    active_turns: Mutex<HashMap<(String, String), ActiveTurn>>,
    active_tools: Mutex<HashMap<(String, String, String), ActiveTool>>,
    recent_completed_stops: Mutex<HashMap<(String, String), (Instant, String)>>,
    eval_runner: Mutex<Option<EvalRunner>>,
}

impl TraceBridgeRuntime {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_eval_runner(&self, runner: EvalRunner) {
        if let Ok(mut g) = self.eval_runner.lock() {
            *g = Some(runner);
        }
    }

    /// Dispatches a newly ingested trace span to any enabled live online `EvalTarget`s.
    pub fn dispatch_live_eval(&self, span: &Value) -> usize {
        let runner = { self.eval_runner.lock().ok().and_then(|g| g.clone()) };
        let Some(runner) = runner else {
            return 0;
        };
        let attrs = span.get("attributes").cloned().unwrap_or_else(|| json!({}));
        let harness = attrs
            .get("harness")
            .and_then(|v| v.as_str())
            .or_else(|| span.get("agent").and_then(|v| v.as_str()))
            .unwrap_or("harness")
            .to_string();
        let model = attrs
            .get("model")
            .or_else(|| attrs.get("gen_ai.request.model"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let prompt = attrs
            .get("prompt")
            .or_else(|| attrs.get("input"))
            .or_else(|| attrs.get("user_prompt"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let output = attrs
            .get("output")
            .or_else(|| attrs.get("response"))
            .or_else(|| attrs.get("assistant_output"))
            .and_then(|v| v.as_str())
            .map(String::from);
        runner.evaluate_live_trace_async(LiveTraceEvalSnapshot {
            trace_id: span["trace_id"].as_str().unwrap_or("").to_string(),
            span_id: span["span_id"].as_str().unwrap_or("").to_string(),
            seat_id: span["seat_id"].as_str().map(String::from),
            harness,
            model,
            kind: span["kind"].as_str().unwrap_or("event").to_string(),
            name: span["name"].as_str().unwrap_or("span").to_string(),
            status: span["status"].as_str().unwrap_or("ok").to_string(),
            prompt,
            output,
            latency_ms: span["latency_ms"].as_i64(),
            cost_usd: span["cost_usd"].as_f64(),
            attributes: attrs,
        })
    }

    pub fn ingest_endpoint(&self) -> Option<String> {
        self.ingest_bound
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|b| format!("http://{b}/v1/traces")))
    }

    pub fn ingest_bind(&self) -> Option<String> {
        self.ingest_bound.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_ingest_bind(&self, bind: Option<String>) {
        if let Ok(mut g) = self.ingest_bound.lock() {
            *g = bind;
        }
    }

    pub fn record_forward_ok(&self) {
        self.forwarded_count.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.last_export_error.lock() {
            *g = None;
        }
    }

    pub fn record_forward_err(&self, err: String) {
        self.failed_count.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.last_export_error.lock() {
            *g = Some(err);
        }
    }

    pub fn export_snapshot(&self, store: &Storage) -> Value {
        let enabled = store.otlp_export_enabled();
        let endpoint = store.otlp_export_endpoint();
        let preset = store.otlp_export_preset();
        let has_headers = !store.otlp_export_headers().is_empty();
        let last_error = self.last_export_error.lock().ok().and_then(|g| g.clone());
        json!({
            "enabled": enabled,
            "active": enabled && !endpoint.is_empty(),
            "endpoint": endpoint,
            "preset": preset,
            "has_headers": has_headers,
            "forwarded_count": self.forwarded_count.load(Ordering::Relaxed),
            "failed_count": self.failed_count.load(Ordering::Relaxed),
            "last_error": last_error,
        })
    }

    /// Correlates PreInvocation -> PostInvocation and PreToolUse -> PostToolUse spans per
    /// `(seat_or_session, harness)` into the same `trace_id`, populates elapsed `latency_ms`,
    /// enriches missing AGY transcript fields if needed, and auto-computes `cost_usd`.
    pub fn correlate_and_enrich_span(&self, params: &mut Value, allow_daemon_transcript_reads: bool) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        let tpath_str = if allow_daemon_transcript_reads {
            obj.get("attributes")
                .and_then(|a| a.get("transcript_path"))
                .and_then(|v| v.as_str())
                .map(String::from)
        } else {
            None
        };
        let sess_id_str = obj
            .get("attributes")
            .and_then(|a| a.get("session_id").or_else(|| a.get("conversation_id")))
            .and_then(|v| v.as_str())
            .map(String::from);
        let orig_harness = obj
            .get("agent")
            .or_else(|| obj.get("harness"))
            .and_then(|v| v.as_str())
            .unwrap_or("harness")
            .to_string();
        if allow_daemon_transcript_reads
            && orig_harness.eq_ignore_ascii_case("claude")
            && is_grok_invocation(tpath_str.as_deref(), sess_id_str.as_deref(), false)
        {
            obj.insert("agent".into(), json!("grok"));
            if let Some(attrs) = obj.get_mut("attributes").and_then(|a| a.as_object_mut()) {
                attrs.insert("harness".into(), json!("grok"));
            }
            if let Some(nm) = obj.get("name").and_then(|v| v.as_str()).map(String::from)
                && let Some(rest) = nm.strip_prefix("claude.")
            {
                obj.insert("name".into(), json!(format!("grok.{rest}")));
            }
        }
        let harness = obj
            .get("agent")
            .or_else(|| obj.get("harness"))
            .and_then(|v| v.as_str())
            .unwrap_or("harness")
            .to_string();
        let event = obj
            .get("attributes")
            .and_then(|a| a.get("event"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let event_l = event.to_ascii_lowercase();
        let seat_key = obj
            .get("seat_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(canonical_seat_key)
            .or_else(|| {
                obj.get("attributes")
                    .and_then(|a| a.get("conversation_id").or_else(|| a.get("session_id")))
                    .and_then(|v| v.as_str())
                    .map(|s| format!("sess:{s}"))
            })
            .unwrap_or_else(|| "global".to_string());

        let tool_name = obj
            .get("attributes")
            .and_then(|a| a.get("tool_name"))
            .and_then(|v| v.as_str())
            .map(String::from);

        let now = Instant::now();
        let stale_cutoff = Duration::from_secs(1800);

        let is_pre_turn = matches!(
            event_l.as_str(),
            "preinvocation" | "sessionstart" | "session.created" | "userpromptsubmit"
        );
        let is_post_turn = matches!(
            event_l.as_str(),
            "postinvocation" | "stop" | "sessionend" | "session.idle" | "session.error"
        );
        let is_pre_tool = matches!(
            event_l.as_str(),
            "pretooluse" | "tool.execute.before" | "beforeshellexecution"
        );
        let is_post_tool = matches!(
            event_l.as_str(),
            "posttooluse" | "tool.execute.after" | "afterfileedit"
        );

        let turn_key = (seat_key.clone(), harness.clone());

        if is_pre_turn {
            let trace_id = obj
                .get("trace_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::now_v7().simple()));
            let pre_span_id = obj
                .get("span_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("sp_{}", uuid::Uuid::now_v7().simple()));
            obj.insert("trace_id".into(), json!(trace_id));
            obj.insert("pre_span_id".into(), json!(pre_span_id));
            let prompt = obj
                .get("attributes")
                .and_then(|a| a.get("prompt"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let conv_id = obj
                .get("attributes")
                .and_then(|a| a.get("conversation_id").or_else(|| a.get("session_id")))
                .and_then(|v| v.as_str())
                .map(String::from);
            if let Ok(mut turns) = self.active_turns.lock() {
                turns.retain(|_, v| now.duration_since(v.started_at) < stale_cutoff);
                if turns.len() >= 4096
                    && !turns.contains_key(&turn_key)
                    && let Some(oldest) = turns
                        .iter()
                        .min_by_key(|(_, v)| v.started_at)
                        .map(|(k, _)| k.clone())
                {
                    turns.remove(&oldest);
                }
                turns.insert(
                    turn_key,
                    ActiveTurn {
                        trace_id,
                        root_span_id: pre_span_id,
                        started_at: now,
                        prompt,
                        conversation_id: conv_id,
                    },
                );
            }
        } else if is_post_turn {
            let active = self.active_turns.lock().ok().and_then(|mut turns| {
                turns.remove(&turn_key).or_else(|| {
                    // Fallback: if Grok SessionStart/UserPromptSubmit arrived before session dir
                    // existed and was keyed under ("claude"), match by identical conversation_id.
                    if harness.eq_ignore_ascii_case("grok") {
                        let fallback_key = (seat_key.clone(), "claude".to_string());
                        let cid_matches = turns.get(&fallback_key).is_some_and(|at| {
                            at.conversation_id.is_some() && at.conversation_id == sess_id_str
                        });
                        if cid_matches {
                            return turns.remove(&fallback_key);
                        }
                    }
                    None
                })
            });
            if let Some(at) = active {
                obj.insert("trace_id".into(), json!(at.trace_id));
                obj.insert("completed_parent_span_id".into(), json!(at.root_span_id));
                if obj
                    .get("parent_span_id")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.is_empty())
                {
                    obj.insert("parent_span_id".into(), json!(at.root_span_id));
                }
                if obj.get("latency_ms").and_then(|v| v.as_i64()).is_none() {
                    let elapsed = now.duration_since(at.started_at).as_millis() as i64;
                    obj.insert("latency_ms".into(), json!(elapsed.max(1)));
                }
                if let Some(attrs) = obj.get_mut("attributes").and_then(|a| a.as_object_mut()) {
                    if !attrs.contains_key("prompt")
                        && let Some(p) = at.prompt
                    {
                        attrs.insert("prompt".into(), json!(p));
                    }
                    if !attrs.contains_key("conversation_id")
                        && let Some(cid) = at.conversation_id
                    {
                        attrs.insert("conversation_id".into(), json!(cid));
                    }
                }
                // Record completed stop for 5s dedup against duplicate orphan Grok Stop hooks
                if harness.eq_ignore_ascii_case("grok")
                    && let Some(ref sid) = sess_id_str
                    && let Ok(mut recent) = self.recent_completed_stops.lock()
                {
                    recent.retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(10));
                    let sp_hint = obj
                        .get("span_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| format!("sp_{}", uuid::Uuid::now_v7().simple()));
                    obj.insert("pre_span_id".into(), json!(sp_hint));
                    if recent.len() >= 4096
                        && let Some(oldest) = recent
                            .iter()
                            .min_by_key(|(_, (ts, _))| *ts)
                            .map(|(k, _)| k.clone())
                    {
                        recent.remove(&oldest);
                    }
                    recent.insert((seat_key.clone(), sid.clone()), (now, sp_hint));
                }
            } else if harness.eq_ignore_ascii_case("grok")
                && let Some(ref sid) = sess_id_str
                && let Ok(recent) = self.recent_completed_stops.lock()
                && let Some((ts, prev_span_id)) = recent.get(&(seat_key.clone(), sid.clone()))
                && now.duration_since(*ts) < Duration::from_secs(5)
            {
                // Grok Build occasionally fires a duplicate orphan Stop right after the paired Stop.
                obj.insert("deduplicated_span_id".into(), json!(prev_span_id));
                return;
            }
        } else if is_pre_tool {
            let active_turn = self
                .active_turns
                .lock()
                .ok()
                .and_then(|turns| turns.get(&turn_key).cloned());
            if let Some(at) = active_turn {
                obj.insert("trace_id".into(), json!(at.trace_id));
                if obj
                    .get("parent_span_id")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.is_empty())
                {
                    obj.insert("parent_span_id".into(), json!(at.root_span_id));
                }
            }
            let tid = obj
                .get("trace_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::now_v7().simple()));
            let tool_span_id = obj
                .get("span_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("sp_{}", uuid::Uuid::now_v7().simple()));
            obj.insert("pre_span_id".into(), json!(tool_span_id));
            let pid = obj
                .get("parent_span_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let tool_input = obj
                .get("attributes")
                .and_then(|a| a.get("tool_input"))
                .filter(|v| serde_json::to_vec(v).map(|b| b.len() <= 16_384).unwrap_or(false))
                .cloned();
            let tkey = (
                seat_key,
                harness.clone(),
                tool_name.unwrap_or_else(|| "tool".to_string()),
            );
            if let Ok(mut tools) = self.active_tools.lock() {
                tools.retain(|_, v| now.duration_since(v.started_at) < stale_cutoff);
                if tools.len() >= 4096
                    && !tools.contains_key(&tkey)
                    && let Some(oldest) = tools
                        .iter()
                        .min_by_key(|(_, v)| v.started_at)
                        .map(|(k, _)| k.clone())
                {
                    tools.remove(&oldest);
                }
                tools.insert(
                    tkey,
                    ActiveTool {
                        trace_id: tid,
                        tool_span_id,
                        parent_span_id: pid,
                        started_at: now,
                        tool_input,
                    },
                );
            }
        } else if is_post_tool {
            let tkey = (
                seat_key.clone(),
                harness.clone(),
                tool_name.unwrap_or_else(|| "tool".to_string()),
            );
            let active_tool = self
                .active_tools
                .lock()
                .ok()
                .and_then(|mut tools| tools.remove(&tkey));
            if let Some(at) = active_tool {
                obj.insert("trace_id".into(), json!(at.trace_id));
                obj.insert("completed_parent_span_id".into(), json!(at.tool_span_id));
                if obj
                    .get("parent_span_id")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.is_empty())
                {
                    obj.insert(
                        "parent_span_id".into(),
                        json!(at.parent_span_id.unwrap_or(at.tool_span_id)),
                    );
                }
                if obj.get("latency_ms").and_then(|v| v.as_i64()).is_none() {
                    let elapsed = now.duration_since(at.started_at).as_millis() as i64;
                    obj.insert("latency_ms".into(), json!(elapsed.max(1)));
                }
                if let Some(attrs) = obj.get_mut("attributes").and_then(|a| a.as_object_mut())
                    && !attrs.contains_key("tool_input")
                    && let Some(ti) = at.tool_input
                {
                    attrs.insert("tool_input".into(), ti);
                }
            } else if let Ok(turns) = self.active_turns.lock()
                && let Some(at) = turns.get(&turn_key)
            {
                obj.insert("trace_id".into(), json!(at.trace_id));
                if obj
                    .get("parent_span_id")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.is_empty())
                {
                    obj.insert("parent_span_id".into(), json!(at.root_span_id));
                }
            }
        }

        // Daemon-side Grok transcript + usage.json enrichment fallback (Control/local hooks only)
        if allow_daemon_transcript_reads && harness.eq_ignore_ascii_case("grok") && is_post_turn {
            if let Some(ref tp) = tpath_str
                && obj
                    .get("attributes")
                    .and_then(|a| a.get("output"))
                    .is_none()
                && let Some(turn) = read_latest_grok_turn(Path::new(tp))
            {
                apply_agy_turn_to_params(obj, turn);
            }
            if obj.get("input_tokens").and_then(|v| v.as_i64()).is_none()
                && let Some(ref sid) = sess_id_str
                && let Some(usage) = read_grok_usage_json(sid)
            {
                apply_agy_turn_to_params(obj, usage);
            }
        }

        // Daemon-side Claude Code JSONL transcript enrichment fallback (Control/local hooks only)
        if allow_daemon_transcript_reads
            && harness.eq_ignore_ascii_case("claude")
            && is_post_turn
            && obj.get("input_tokens").and_then(|v| v.as_i64()).is_none()
            && let Some(ref tp) = tpath_str
            && let Some(turn) = read_latest_claude_turn(Path::new(tp))
        {
            apply_agy_turn_to_params(obj, turn);
        }

        // Daemon-side AGY transcript enrichment fallback if CLI didn't already populate tokens (Control/local hooks only)
        if allow_daemon_transcript_reads
            && harness.eq_ignore_ascii_case("agy")
            && is_post_turn
            && obj.get("input_tokens").and_then(|v| v.as_i64()).is_none()
        {
            let conv_id = obj
                .get("attributes")
                .and_then(|a| a.get("conversation_id").or_else(|| a.get("session_id")))
                .and_then(|v| v.as_str())
                .map(String::from);
            let tpath = obj
                .get("attributes")
                .and_then(|a| a.get("transcript_path"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
            if let Some(turn) = read_latest_agy_turn(tpath.as_deref(), conv_id.as_deref()) {
                apply_agy_turn_to_params(obj, turn);
            }
        }

        // Auto-compute cost_usd whenever tokens are present and cost_usd is missing or <= 0
        let in_tok = obj.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let out_tok = obj.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let cache_tok = obj
            .get("cache_read_tokens")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                obj.get("attributes").and_then(|a| {
                    a.get("cache_read_tokens")
                        .or_else(|| a.get("cached_input_tokens"))
                        .and_then(|v| v.as_i64())
                })
            })
            .unwrap_or(0);
        let cache_write_tok = obj
            .get("cache_write_tokens")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                obj.get("attributes").and_then(|a| {
                    a.get("cache_write_tokens")
                        .or_else(|| a.get("cache_creation_input_tokens"))
                        .and_then(|v| v.as_i64())
                })
            })
            .unwrap_or(0);
        let existing_cost = obj.get("cost_usd").and_then(|v| v.as_f64());
        if existing_cost.is_none_or(|c| c <= 0.0)
            && (in_tok > 0 || out_tok > 0 || cache_tok > 0 || cache_write_tok > 0)
        {
            let model = obj
                .get("model")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    obj.get("attributes").and_then(|a| {
                        a.get("gen_ai.request.model")
                            .or_else(|| a.get("model"))
                            .and_then(|v| v.as_str())
                    })
                });
            if let Some(cost) = estimate_cost_usd_full(
                model,
                Some(&harness),
                in_tok,
                cache_tok,
                cache_write_tok,
                out_tok,
            ) {
                obj.insert("cost_usd".into(), json!(cost));
            }
        }
    }
}

fn canonical_seat_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let normalize_pane_tail = |tail: &str| -> String {
        let slug = tail
            .strip_prefix("pane-")
            .or_else(|| {
                if tail.len() >= 2
                    && tail.starts_with('p')
                    && tail.as_bytes()[1].is_ascii_alphanumeric()
                {
                    Some(&tail[1..])
                } else {
                    None
                }
            })
            .unwrap_or(tail);
        slug.to_ascii_lowercase()
    };
    if trimmed.contains(':') {
        let segs: Vec<&str> = trimmed.split(':').collect();
        // Only collapse 4-segment interactive pane addresses (`m<id>:w<id>:t<id>:p<id>`)
        // to match bare `pane-<id>` aliases. Preserve `<run_id>:<role>` namespaces strictly
        // so seats across different bundle runs can never collide!
        if segs.len() == 4
            && segs[0].starts_with('m')
            && segs[1].starts_with('w')
            && segs[2].starts_with('t')
        {
            return normalize_pane_tail(segs[3]);
        }
        return trimmed.to_ascii_lowercase();
    }
    normalize_pane_tail(trimmed)
}

fn has_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == word)
}

/// Up-to-date 2025-2026 published API model pricing table (USD per 1M tokens:
/// `(input, cache_read, cache_write, output)`), matching `web/src/lib/model-pricing.ts` 1:1.
pub fn lookup_model_pricing(model: Option<&str>, harness: Option<&str>) -> (f64, f64, f64, f64) {
    let raw = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| harness.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");
    if raw.is_empty() {
        return (2.0, 0.2, 2.0, 10.0);
    }
    let m = raw.to_ascii_lowercase();
    let norm = m.replace(['_', ' '], "-");

    // 1. Explicitly free / local / mock models
    if has_word(&m, "free")
        || has_word(&m, "mock")
        || norm.contains("big-pickle")
        || norm.contains("muse-ember")
        || norm.contains("subq-savant")
        || norm.contains("ollama")
        || norm.contains("local-llm")
    {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // 2. Anthropic Claude (2026 5.x + 2025 4.x / 3.x families)
    if (norm.contains("fable-5.2") || norm.contains("mythos-5.2")) && norm.contains("claude") {
        return (8.0, 0.2, 10.0, 40.0);
    }
    if norm.contains("fable-5.2") || norm.contains("mythos-5.2") {
        return (8.0, 0.2, 10.0, 40.0);
    }
    if norm.contains("fable-5.1") {
        return (10.0, 0.25, 12.5, 50.0);
    }
    if norm.contains("opus-5") {
        return (4.0, 0.2, 5.0, 20.0);
    }
    if norm.contains("sonnet-5") {
        return (2.0, 0.1, 2.5, 10.0);
    }
    if norm.contains("haiku-5") {
        return (0.1, 0.01, 0.125, 0.5);
    }
    if norm.contains("opus-4.5")
        || norm.contains("opus-4.6")
        || norm.contains("4.5-opus")
        || norm.contains("4.6-opus")
    {
        return (5.0, 0.5, 6.25, 25.0);
    }
    if norm.contains("opus-4") || norm.contains("4-opus") || norm.contains("opus") {
        return (15.0, 1.5, 18.75, 75.0);
    }
    if norm.contains("sonnet-4")
        || norm.contains("3.5-sonnet")
        || norm.contains("3.7-sonnet")
        || norm.contains("sonnet")
    {
        return (3.0, 0.3, 3.75, 15.0);
    }
    if norm.contains("haiku-4") {
        return (1.0, 0.1, 1.25, 5.0);
    }
    if norm.contains("3.5-haiku") || norm.contains("haiku") {
        return (0.8, 0.08, 1.0, 4.0);
    }

    // 3. OpenAI GPT-6 / GPT-5 / Codex / o-series / GPT-4 families
    if norm.contains("6.2-astra")
        || norm.contains("6.3-astra")
        || norm.contains("astra-6.2")
        || norm.contains("astra-6.3")
    {
        return (8.0, 0.4, 8.0, 40.0);
    }
    if norm.contains("6-astra") || has_word(&m, "astra") {
        return (10.0, 1.0, 10.0, 50.0);
    }
    if norm.contains("6-sol") || norm.contains("6.1-sol") || norm.contains("6.2-sol") || has_word(&m, "sol") {
        return (2.0, 0.1, 2.0, 10.0);
    }
    if norm.contains("6-terra") || norm.contains("6.1-terra") || has_word(&m, "terra") {
        return (1.0, 0.05, 1.0, 5.0);
    }
    if norm.contains("6-luna") || has_word(&m, "luna") {
        return (0.1, 0.01, 0.1, 0.5);
    }
    if norm.contains("gpt-5-mini") || norm.contains("gpt-5-nano") {
        return (0.25, 0.025, 0.25, 2.0);
    }
    if norm.contains("gpt-5") || norm.contains("codex-mini") {
        return (1.75, 0.175, 1.75, 14.0);
    }
    if has_word(&m, "o3") || norm.contains("o3-pro") {
        if !norm.contains("o3-mini") {
            return (2.0, 0.5, 2.0, 8.0);
        }
    }
    if norm.contains("o4-mini") || norm.contains("o3-mini") {
        return (1.1, 0.275, 1.1, 4.4);
    }
    if norm.contains("gpt-4.1-mini") || norm.contains("gpt-4.1-nano") {
        return (0.4, 0.1, 0.4, 1.6);
    }
    if norm.contains("gpt-4.1") {
        return (2.0, 0.5, 2.0, 8.0);
    }
    if norm.contains("gpt-4o-mini") {
        return (0.15, 0.075, 0.15, 0.6);
    }
    if norm.contains("gpt-4o") {
        return (2.5, 1.25, 2.5, 10.0);
    }

    // 4. Google Gemini (2026 4.x Neon/Carbon/Hydrogen/Helium + 3.x + 2.5 families)
    if norm.contains("4-carbon") || has_word(&m, "carbon") {
        return (4.0, 0.4, 4.0, 20.0);
    }
    if norm.contains("4-neon") || has_word(&m, "neon") {
        return (3.0, 0.3, 3.0, 15.0);
    }
    if norm.contains("4-hydrogen")
        || norm.contains("4-helium")
        || has_word(&m, "hydrogen")
        || has_word(&m, "helium")
    {
        return (1.5, 0.15, 1.5, 7.5);
    }
    if norm.contains("3.5-flash-lite") || norm.contains("flash-lite") {
        return (0.3, 0.03, 0.3, 2.5);
    }
    if norm.contains("3.8-flash") || norm.contains("3.5-flash") {
        return (0.75, 0.075, 0.75, 3.75);
    }
    if norm.contains("2.5-pro") || norm.contains("3-pro") {
        return (1.25, 0.3125, 1.25, 10.0);
    }
    if norm.contains("2.5-flash") || norm.contains("2.0-flash") || norm.contains("flash") {
        return (0.3, 0.075, 0.3, 2.5);
    }

    // 5. xAI Grok (2026 4.x + 3.x families)
    if norm.contains("grok-4.6") || norm.contains("grok-4.7") {
        return (2.0, 0.5, 2.0, 6.0);
    }
    if norm.contains("grok-4.5") {
        return (2.0, 0.3, 2.0, 6.0);
    }
    if norm.contains("grok-4.3") || norm.contains("grok-4.2") || norm.contains("grok-code") {
        return (1.25, 0.2, 1.25, 2.5);
    }
    if norm.contains("grok-3") || norm.contains("grok-4") {
        return (3.0, 0.75, 3.0, 15.0);
    }

    // 6. Open-weight models (DeepSeek, Qwen, Kimi)
    if norm.contains("deepseek-r1") {
        return (0.55, 0.14, 0.55, 2.19);
    }
    if norm.contains("deepseek") {
        return (0.27, 0.07, 0.27, 1.1);
    }
    if norm.contains("qwen") {
        return (0.3, 0.06, 0.3, 1.2);
    }
    if norm.contains("kimi") || norm.contains("moonshot") {
        return (0.6, 0.15, 0.6, 2.5);
    }

    // 7. Harness-level fallbacks (try harness explicitly if model was unrecognized)
    let h = harness.unwrap_or(&m).to_ascii_lowercase();
    if h.contains("claude") || h.contains("anthropic") || m.contains("claude") {
        (3.0, 0.3, 3.75, 15.0)
    } else if h.contains("codex") || h.contains("openai") || m.contains("gpt") {
        (1.75, 0.175, 1.75, 14.0)
    } else if h.contains("agy") || h.contains("antigravity") || h.contains("gemini") || m.contains("gemini") {
        (3.0, 0.3, 3.0, 15.0)
    } else if h.contains("grok") || h.contains("xai") || m.contains("grok") {
        (2.0, 0.3, 2.0, 6.0)
    } else {
        (2.0, 0.2, 2.0, 10.0)
    }
}

/// Returns true when the provider/harness reports `input_tokens` INCLUSIVE of `cache_read_tokens`
/// (e.g. OpenAI Codex `input_token_count`, xAI Grok, raw Gemini API) so `uncached_input` must
/// subtract `cache_read_tokens` to avoid 4–18x double-charging cached prompt tokens.
/// Anthropic/Claude, OpenCode SDK, and AGY `transcript.jsonl` already report uncached `input_tokens`
/// separately from `cache_read_tokens`.
fn input_tokens_include_cache_read(model: Option<&str>, harness: Option<&str>) -> bool {
    let h = harness.unwrap_or("").trim().to_ascii_lowercase();
    let m = model.unwrap_or("").trim().to_ascii_lowercase();
    if h == "claude" || h == "opencode" || h == "agy" {
        return false;
    }
    if m.contains("claude")
        || m.contains("opus")
        || m.contains("sonnet")
        || m.contains("haiku")
        || m.contains("fable")
        || m.contains("mythos")
    {
        return false;
    }
    true
}

/// Estimates USD cost from token counts using 2025-2026 published pricing (including
/// `cache_read_tokens` and `cache_write_tokens`), matching `web/src/lib/model-pricing.ts` 1:1.
pub fn estimate_cost_usd_full(
    model: Option<&str>,
    harness: Option<&str>,
    input_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    output_tokens: i64,
) -> Option<f64> {
    let raw_in = input_tokens.max(0);
    let cr_i = cache_read_tokens.max(0);
    let cw_i = cache_write_tokens.max(0);
    let out_i = output_tokens.max(0);
    if raw_in == 0 && cr_i == 0 && cw_i == 0 && out_i == 0 {
        return None;
    }
    let uncached_in = if input_tokens_include_cache_read(model, harness) && cr_i > 0 && raw_in >= cr_i {
        raw_in.saturating_sub(cr_i)
    } else {
        raw_in
    };
    let in_t = uncached_in as f64;
    let cr_t = cr_i as f64;
    let cw_t = cw_i as f64;
    let out_t = out_i as f64;
    let (in_rate, cr_rate, cw_rate, out_rate) = lookup_model_pricing(model, harness);
    let usd = (in_t * in_rate + cr_t * cr_rate + cw_t * cw_rate + out_t * out_rate) / 1_000_000.0;
    Some((usd * 1_000_000.0).round() / 1_000_000.0)
}

pub fn estimate_cost_usd(
    model: Option<&str>,
    harness: Option<&str>,
    input_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
) -> Option<f64> {
    estimate_cost_usd_full(model, harness, input_tokens, cache_read_tokens, 0, output_tokens)
}

#[derive(Debug, Clone, Default)]
pub struct AgyTranscriptTurn {
    pub conversation_id: Option<String>,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: Option<f64>,
    pub prompt: Option<String>,
    pub output: Option<String>,
    pub tool_calls: u64,
    pub turn_steps: u64,
}

fn strip_user_request_tags(raw: &str) -> String {
    let trimmed = raw.trim();
    for (open, close) in [
        ("<USER_REQUEST>", "</USER_REQUEST>"),
        ("<user_query>", "</user_query>"),
    ] {
        if let Some(start) = trimmed.find(open) {
            let after = &trimmed[start + open.len()..];
            let body = match after.find(close) {
                Some(end) => &after[..end],
                None => after,
            };
            return body.trim().to_string();
        }
    }
    trimmed.to_string()
}

pub fn is_grok_transcript_path(path: Option<&str>) -> bool {
    path.is_some_and(|p| p.contains("/.grok/") || p.contains("\\.grok\\"))
}

fn is_claude_transcript_path(path: Option<&str>) -> bool {
    path.is_some_and(|p| p.contains("/.claude/") || p.contains("\\.claude\\"))
}

#[cfg(target_os = "linux")]
fn ancestor_process_is_grok() -> bool {
    // Walk up 3 parent PIDs in /proc to check if our hook was spawned by a `grok` binary.
    // Never inspect global shell env like `GROK_UPDATE_CHANNEL` which Claude also inherits!
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..3 {
        if pid <= 1 {
            break;
        }
        if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm"))
            && comm.trim().to_ascii_lowercase().contains("grok")
        {
            return true;
        }
        if let Ok(cmdline) = fs::read_to_string(format!("/proc/{pid}/cmdline"))
            && cmdline.to_ascii_lowercase().contains("grok")
        {
            return true;
        }
        let next_ppid = fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|st| {
                st.lines().find_map(|l| {
                    l.strip_prefix("PPid:")
                        .and_then(|v| v.trim().parse::<u32>().ok())
                })
            })
            .unwrap_or(0);
        if next_ppid == 0 || next_ppid == pid {
            break;
        }
        pid = next_ppid;
    }
    false
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_ppid_and_rest(line: &str) -> Option<(u32, &str)> {
    let s = line.trim_start();
    let end = s.find(char::is_whitespace)?;
    let ppid: u32 = s[..end].parse().ok()?;
    let rest = s[end..].trim();
    Some((ppid, rest))
}

#[cfg(target_os = "macos")]
fn ancestor_process_is_grok() -> bool {
    // Walk up 3 parent PIDs via `ps` to check if our hook was spawned by a `grok` binary.
    // Never inspect global shell env like `GROK_UPDATE_CHANNEL` which Claude also inherits!
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..3 {
        if pid <= 1 {
            break;
        }
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "ppid=,comm=,args=", "-p", &pid.to_string()])
            .output()
        else {
            break;
        };
        if !out.status.success() {
            break;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let Some(line) = stdout.lines().find(|l| !l.trim().is_empty()) else {
            break;
        };
        let Some((next_ppid, rest)) = parse_ps_ppid_and_rest(line) else {
            break;
        };
        if rest.to_ascii_lowercase().contains("grok") {
            return true;
        }
        if next_ppid == 0 || next_ppid == pid {
            break;
        }
        pid = next_ppid;
    }
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ancestor_process_is_grok() -> bool {
    false
}

/// Detects whether a hook firing via `~/.claude/settings.json` actually originated from Grok Build.
/// Guards strictly against misclassifying real Claude Code (which sets `CLAUDECODE=1` and writes
/// transcripts under `/.claude/`).
pub fn is_grok_invocation(
    transcript_path: Option<&str>,
    session_id: Option<&str>,
    check_process_ancestry: bool,
) -> bool {
    if is_claude_transcript_path(transcript_path) {
        return false;
    }
    if is_grok_transcript_path(transcript_path) {
        return true;
    }
    if let Some(sid) = session_id.filter(|s| {
        let t = s.trim();
        !t.is_empty()
            && t != "."
            && t != ".."
            && !t.contains("..")
            && !t.contains('/')
            && !t.contains('\\')
    }) && home_dir()
        .join(".grok/agent-host/sessions")
        .join(sid.trim())
        .exists()
    {
        return true;
    }
    if check_process_ancestry
        && std::env::var_os("CLAUDECODE").is_none()
        && ancestor_process_is_grok()
    {
        return true;
    }
    false
}

/// Parses Grok Build's per-session `usage.json` (`~/.grok/agent-host/sessions/<sid>/usage.json`),
/// preferring the latest entry in `turns[]` and falling back to the top-level `session` totals.
pub fn parse_grok_usage_json(raw: &str) -> Option<AgyTranscriptTurn> {
    let doc: Value = serde_json::from_str(raw).ok()?;
    let slice = doc
        .get("turns")
        .and_then(|v| v.as_array())
        .and_then(|a| a.last())
        .or_else(|| doc.get("session"))?;
    let model = slice["primaryModelId"]
        .as_str()
        .or_else(|| doc["session"]["primaryModelId"].as_str())
        .or_else(|| {
            slice["modelUsage"]
                .as_object()
                .and_then(|m| m.keys().next())
                .map(String::as_str)
        })
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    let input_tokens = parse_i64_val(slice.get("inputTokens")).unwrap_or(0);
    let output_tokens = parse_i64_val(slice.get("outputTokens")).unwrap_or(0);
    let cache_read_tokens = parse_i64_val(slice.get("cachedReadTokens")).unwrap_or(0);
    let cache_write_tokens = parse_i64_val(slice.get("cacheCreationTokens")).unwrap_or(0);
    let reasoning_tokens = parse_i64_val(slice.get("reasoningTokens")).unwrap_or(0);
    if model.is_none() && input_tokens == 0 && output_tokens == 0 && cache_read_tokens == 0 {
        return None;
    }
    Some(AgyTranscriptTurn {
        conversation_id: doc["sessionId"].as_str().map(String::from),
        model,
        input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
        reasoning_tokens,
        cost_usd: None,
        prompt: None,
        output: None,
        tool_calls: 0,
        turn_steps: parse_i64_val(slice.get("modelCalls")).unwrap_or(0).max(0) as u64,
    })
}

pub fn read_grok_usage_json(session_id: &str) -> Option<AgyTranscriptTurn> {
    let sid = session_id.trim();
    if sid.is_empty()
        || sid == "."
        || sid == ".."
        || sid.contains("..")
        || sid.contains('/')
        || sid.contains('\\')
    {
        return None;
    }
    let base = home_dir().join(".grok/agent-host/sessions");
    let path = base.join(sid).join("usage.json");
    let canon_base = fs::canonicalize(&base).ok()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let canon_path = fs::canonicalize(&path).ok()?;
    if !canon_path.starts_with(&canon_base) {
        return None;
    }
    let f = fs::File::open(canon_path).ok()?;
    let mut raw_bytes = Vec::new();
    std::io::Read::take(f, 256 * 1024 + 1)
        .read_to_end(&mut raw_bytes)
        .ok()?;
    if raw_bytes.len() > 256 * 1024 {
        return None;
    }
    let raw = String::from_utf8(raw_bytes).ok()?;
    parse_grok_usage_json(&raw)
}

fn is_claude_genuine_user_prompt(rec: &Value) -> Option<String> {
    if rec["type"].as_str() != Some("user") {
        return None;
    }
    let content = &rec["message"]["content"];
    if let Some(s) = content.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        let mut texts = Vec::new();
        for part in arr {
            if part["type"].as_str() == Some("text")
                && let Some(t) = part["text"].as_str().map(str::trim).filter(|s| !s.is_empty())
            {
                texts.push(t.to_string());
            }
        }
        if !texts.is_empty() {
            return Some(texts.join("\n"));
        }
    }
    None
}

/// Parses the latest turn from a Claude Code JSONL transcript (`~/.claude/projects/.../<id>.jsonl`),
/// aggregating deduplicated `assistant` messages since the last genuine `user` prompt and
/// consulting `cost-state` for exact session/turn cost when available.
pub fn parse_claude_transcript_text(
    jsonl: &str,
    conversation_id: Option<String>,
) -> Option<AgyTranscriptTurn> {
    let mut records: Vec<Value> = Vec::new();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            records.push(v);
        }
    }
    if records.is_empty() {
        return None;
    }

    let genuine_user_indices: Vec<usize> = records
        .iter()
        .enumerate()
        .filter_map(|(i, r)| is_claude_genuine_user_prompt(r).map(|_| i))
        .collect();
    let last_user_idx = genuine_user_indices.last().copied();
    let start_idx = last_user_idx.unwrap_or(0);

    let mut turn = AgyTranscriptTurn {
        conversation_id,
        ..Default::default()
    };
    if let Some(idx) = last_user_idx
        && let Some(p) = is_claude_genuine_user_prompt(&records[idx])
    {
        turn.prompt = Some(redact_secrets_str(&p));
    }

    // Deduplicate assistant messages by `message.id` (keep latest line per id) to avoid double counting
    let mut assistant_order: Vec<String> = Vec::new();
    let mut assistant_by_id: HashMap<String, &Value> = HashMap::new();
    for (idx, rec) in records[start_idx..].iter().enumerate() {
        if rec["type"].as_str() != Some("assistant") {
            continue;
        }
        let key = rec["message"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("anon_{idx}"));
        if !assistant_by_id.contains_key(&key) {
            assistant_order.push(key.clone());
        }
        assistant_by_id.insert(key, rec);
    }

    for key in &assistant_order {
        let Some(rec) = assistant_by_id.get(key) else {
            continue;
        };
        let msg = &rec["message"];
        turn.turn_steps += 1;
        if let Some(m) = msg["model"].as_str().filter(|s| !s.is_empty()) {
            turn.model = Some(m.to_string());
        }
        if let Some(u) = msg.get("usage") {
            turn.input_tokens += parse_i64_val(u.get("input_tokens")).unwrap_or(0);
            turn.cache_read_tokens += parse_i64_val(u.get("cache_read_input_tokens")).unwrap_or(0);
            turn.cache_write_tokens +=
                parse_i64_val(u.get("cache_creation_input_tokens")).unwrap_or(0);
            turn.output_tokens += parse_i64_val(u.get("output_tokens")).unwrap_or(0);
        }
        let (txt, tc) = extract_grok_message_text(rec);
        turn.tool_calls += tc;
        if let Some(t) = txt {
            turn.output = Some(redact_secrets_str(&t));
        }
    }

    // Check `cost-state` lines for exact cost (delta from previous cost-state, or total on single-turn)
    let prev_cost = records[..start_idx]
        .iter()
        .rev()
        .find(|r| r["type"].as_str() == Some("cost-state"))
        .and_then(|r| r["totalCostUSD"].as_f64());
    let latest_cost_rec = records[start_idx..]
        .iter()
        .rev()
        .find(|r| r["type"].as_str() == Some("cost-state"));
    if let Some(cs) = latest_cost_rec {
        if let Some(total) = cs["totalCostUSD"].as_f64() {
            if let Some(prev) = prev_cost {
                if total > prev {
                    turn.cost_usd = Some(((total - prev) * 1_000_000.0).round() / 1_000_000.0);
                }
            } else if genuine_user_indices.len() <= 1 && total > 0.0 {
                turn.cost_usd = Some((total * 1_000_000.0).round() / 1_000_000.0);
            }
        }
        // Fallback if assistant usage lines were absent but modelUsage is populated
        if turn.input_tokens == 0
            && turn.output_tokens == 0
            && turn.cache_read_tokens == 0
            && turn.cache_write_tokens == 0
            && let Some(mu) = cs["modelUsage"].as_object()
            && let Some((mname, mval)) = mu.iter().next()
        {
            if turn.model.is_none() {
                turn.model = Some(mname.clone());
            }
            turn.input_tokens = parse_i64_val(mval.get("inputTokens")).unwrap_or(0);
            turn.output_tokens = parse_i64_val(mval.get("outputTokens")).unwrap_or(0);
            turn.cache_read_tokens = parse_i64_val(mval.get("cacheReadInputTokens")).unwrap_or(0);
            turn.cache_write_tokens =
                parse_i64_val(mval.get("cacheCreationInputTokens")).unwrap_or(0);
        }
    }

    if turn.prompt.is_none()
        && turn.output.is_none()
        && turn.model.is_none()
        && turn.input_tokens == 0
        && turn.output_tokens == 0
    {
        return None;
    }
    Some(turn)
}

fn is_confined_transcript_file(path: &Path, expected_home_subdir: &str, test_marker: &str) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    let base = home_dir().join(expected_home_subdir);
    if let Ok(canon_base) = fs::canonicalize(&base)
        && canon.starts_with(&canon_base)
    {
        return Some(canon);
    }
    #[cfg(test)]
    {
        if let Ok(canon_tmp) = fs::canonicalize(std::env::temp_dir())
            && canon.starts_with(&canon_tmp)
            && (test_marker.is_empty() || canon.to_string_lossy().contains(test_marker))
        {
            return Some(canon);
        }
    }
    let _ = test_marker;
    None
}

pub fn read_latest_claude_turn(path: &Path) -> Option<AgyTranscriptTurn> {
    let confined = is_confined_transcript_file(path, ".claude/projects", "/.claude/projects/")?;
    let cid = confined
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned());
    let tail = read_file_tail_utf8(&confined, 1024 * 1024)?;
    parse_claude_transcript_text(&tail, cid)
}

fn extract_grok_message_text(rec: &Value) -> (Option<String>, u64) {
    let mut texts = Vec::new();
    let mut tool_calls = 0u64;
    if let Some(content) = rec["message"]["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("text") => {
                    if let Some(t) = part["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        texts.push(t.to_string());
                    }
                }
                Some("tool_use") => tool_calls += 1,
                _ => {}
            }
        }
    } else if let Some(s) = rec["message"]["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        texts.push(s.to_string());
    }
    let combined = if texts.is_empty() {
        None
    } else {
        Some(texts.join("\n"))
    };
    (combined, tool_calls)
}

/// Parses the latest user/assistant turn from a Grok Build JSONL transcript
/// (`~/.grok/agent-host/projects/.../agent-transcripts/<id>/<id>.jsonl`).
pub fn parse_grok_transcript_text(
    jsonl: &str,
    conversation_id: Option<String>,
) -> Option<AgyTranscriptTurn> {
    let mut records: Vec<Value> = Vec::new();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            records.push(v);
        }
    }
    if records.is_empty() {
        return None;
    }
    let last_user_idx = records
        .iter()
        .rposition(|r| r["role"].as_str() == Some("user"));
    let start_idx = last_user_idx.unwrap_or(0);

    let mut turn = AgyTranscriptTurn {
        conversation_id,
        ..Default::default()
    };
    if let Some(ui) = last_user_idx.and_then(|i| records.get(i))
        && let (Some(raw_txt), _) = extract_grok_message_text(ui)
    {
        let cleaned = strip_user_request_tags(&raw_txt);
        if !cleaned.is_empty() {
            turn.prompt = Some(redact_secrets_str(&cleaned));
        }
    }

    for rec in &records[start_idx..] {
        if rec["role"].as_str() != Some("assistant") {
            continue;
        }
        turn.turn_steps += 1;
        if let Some(m) = rec["model"]
            .as_str()
            .or_else(|| rec["message"]["model"].as_str())
            .filter(|s| !s.is_empty())
        {
            turn.model = Some(m.to_string());
        }
        if let Some(u) = rec.get("usage").or_else(|| rec["message"].get("usage")) {
            turn.input_tokens += parse_i64_val(u.get("input_tokens").or_else(|| u.get("prompt_tokens"))).unwrap_or(0);
            turn.cache_read_tokens += parse_i64_val(
                u.get("cache_read_input_tokens")
                    .or_else(|| u.get("cached_tokens"))
                    .or_else(|| u.get("cache_read_tokens")),
            )
            .unwrap_or(0);
            turn.output_tokens += parse_i64_val(u.get("output_tokens").or_else(|| u.get("completion_tokens"))).unwrap_or(0);
        }
        let (txt, tc) = extract_grok_message_text(rec);
        turn.tool_calls += tc;
        if let Some(t) = txt {
            turn.output = Some(redact_secrets_str(&t));
        }
    }

    if turn.prompt.is_none() && turn.output.is_none() && turn.turn_steps == 0 {
        return None;
    }
    Some(turn)
}

pub fn read_latest_grok_turn(path: &Path) -> Option<AgyTranscriptTurn> {
    let confined = is_confined_transcript_file(path, ".grok", "/.grok/")?;
    let cid = confined
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned());
    let tail = read_file_tail_utf8(&confined, 512 * 1024)?;
    parse_grok_transcript_text(&tail, cid)
}

fn read_file_tail_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf = Vec::new();
    std::io::Read::take(f, max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    // If we sought mid-line, drop the first partial line
    if len > max_bytes
        && let Some(nl) = s.find('\n')
    {
        s.drain(..=nl);
    }
    Some(s)
}

fn locate_agy_transcript(
    explicit_path: Option<&Path>,
    conversation_id: Option<&str>,
) -> Option<(PathBuf, Option<String>)> {
    if let Some(p) = explicit_path
        && let Some(confined) =
            is_confined_transcript_file(p, ".gemini/antigravity-cli/brain", "")
    {
        let cid = conversation_id.map(String::from).or_else(|| {
            confined
                .ancestors()
                .nth(3)
                .and_then(|a| a.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        });
        return Some((confined, cid));
    }
    let brain_dir = home_dir().join(".gemini/antigravity-cli/brain");
    if let Some(cid) = conversation_id
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && !s.contains("..")
                && !s.contains('/')
                && !s.contains('\\')
        })
    {
        let p = brain_dir
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");
        if let Some(confined) =
            is_confined_transcript_file(&p, ".gemini/antigravity-cli/brain", "/brain/")
        {
            return Some((confined, Some(cid.to_string())));
        }
    }
    // Fallback: pick the most recently modified transcript.jsonl updated within the last 30s
    let entries = fs::read_dir(&brain_dir).ok()?;
    let now = SystemTime::now();
    let mut newest: Option<(SystemTime, PathBuf, String)> = None;
    for entry in entries.flatten() {
        let cid = entry.file_name().to_string_lossy().into_owned();
        let candidate = entry
            .path()
            .join(".system_generated/logs/transcript.jsonl");
        let Some(confined) =
            is_confined_transcript_file(&candidate, ".gemini/antigravity-cli/brain", "/brain/")
        else {
            continue;
        };
        if let Ok(meta) = fs::symlink_metadata(&confined)
            && let Ok(mtime) = meta.modified()
            && now.duration_since(mtime).unwrap_or(Duration::from_secs(999))
                <= Duration::from_secs(30)
            && newest.as_ref().is_none_or(|(best, _, _)| mtime > *best)
        {
            newest = Some((mtime, confined, cid));
        }
    }
    newest.map(|(_, p, cid)| (p, Some(cid)))
}

/// Parses the latest turn (`USER_INPUT` + subsequent `PLANNER_RESPONSE` steps) from an AGY
/// `transcript.jsonl` file.
pub fn parse_agy_transcript_text(
    jsonl: &str,
    conversation_id: Option<String>,
) -> Option<AgyTranscriptTurn> {
    let mut records: Vec<Value> = Vec::new();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            records.push(v);
        }
    }
    if records.is_empty() {
        return None;
    }

    // Find the last USER_INPUT index so we aggregate all PLANNER_RESPONSE steps for that turn
    let last_user_idx = records
        .iter()
        .rposition(|r| r["type"].as_str() == Some("USER_INPUT"));
    let start_idx = last_user_idx.unwrap_or(0);

    let mut turn = AgyTranscriptTurn {
        conversation_id,
        ..Default::default()
    };
    if let Some(ui) = last_user_idx.and_then(|i| records.get(i))
        && let Some(content) = ui["content"].as_str()
    {
        let cleaned = strip_user_request_tags(content);
        if !cleaned.is_empty() {
            turn.prompt = Some(redact_secrets_str(&cleaned));
        }
    }

    for rec in &records[start_idx..] {
        if rec["type"].as_str() != Some("PLANNER_RESPONSE") {
            continue;
        }
        turn.turn_steps += 1;
        if let Some(m) = rec["model"].as_str().filter(|s| !s.is_empty()) {
            turn.model = Some(m.to_string());
        }
        turn.input_tokens += rec["input_tokens"].as_i64().unwrap_or(0);
        turn.cache_read_tokens += rec["cache_read_tokens"].as_i64().unwrap_or(0);
        turn.output_tokens += rec["output_tokens"].as_i64().unwrap_or(0);
        if let Some(tcs) = rec["tool_calls"].as_array() {
            turn.tool_calls += tcs.len() as u64;
        }
        if let Some(out) = rec["content"]
            .as_str()
            .or_else(|| rec["response"].as_str())
            .filter(|s| !s.trim().is_empty())
        {
            turn.output = Some(redact_secrets_str(out));
        }
    }

    if turn.turn_steps == 0 && turn.prompt.is_none() {
        return None;
    }
    Some(turn)
}

pub fn read_latest_agy_turn(
    explicit_path: Option<&Path>,
    conversation_id: Option<&str>,
) -> Option<AgyTranscriptTurn> {
    let (path, cid) = locate_agy_transcript(explicit_path, conversation_id)?;
    let tail = read_file_tail_utf8(&path, 512 * 1024)?;
    parse_agy_transcript_text(&tail, cid)
}

fn apply_agy_turn_to_params(obj: &mut Map<String, Value>, turn: AgyTranscriptTurn) {
    if turn.input_tokens > 0 {
        obj.insert("input_tokens".into(), json!(turn.input_tokens));
    }
    if turn.output_tokens > 0 {
        obj.insert("output_tokens".into(), json!(turn.output_tokens));
    }
    if turn.cache_read_tokens > 0 {
        obj.insert("cache_read_tokens".into(), json!(turn.cache_read_tokens));
    }
    if turn.cache_write_tokens > 0 {
        obj.insert("cache_write_tokens".into(), json!(turn.cache_write_tokens));
    }
    if let Some(c) = turn.cost_usd
        && c > 0.0
    {
        obj.insert("cost_usd".into(), json!(c));
    }
    if let Some(ref m) = turn.model {
        obj.insert("model".into(), json!(m));
    }
    let attrs = obj
        .entry("attributes")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    if let Some(attrs) = attrs {
        if let Some(cid) = turn.conversation_id {
            attrs.insert("conversation_id".into(), json!(cid));
            attrs
                .entry("session_id".to_string())
                .or_insert_with(|| json!(cid));
        }
        if let Some(m) = turn.model {
            attrs.insert("gen_ai.request.model".into(), json!(m));
            attrs.insert("model".into(), json!(m));
        }
        if turn.cache_read_tokens > 0 {
            attrs.insert("cache_read_tokens".into(), json!(turn.cache_read_tokens));
            attrs.insert("cached_input_tokens".into(), json!(turn.cache_read_tokens));
        }
        if turn.cache_write_tokens > 0 {
            attrs.insert("cache_write_tokens".into(), json!(turn.cache_write_tokens));
            attrs.insert(
                "cache_creation_input_tokens".into(),
                json!(turn.cache_write_tokens),
            );
        }
        if turn.reasoning_tokens > 0 {
            attrs.insert("reasoning_tokens".into(), json!(turn.reasoning_tokens));
        }
        if turn.tool_calls > 0 {
            attrs.insert("tool_calls".into(), json!(turn.tool_calls));
        }
        if turn.turn_steps > 0 {
            attrs.insert("turn_steps".into(), json!(turn.turn_steps));
        }
        if let Some(p) = turn.prompt {
            attrs.insert("prompt".into(), json!(p));
        }
        if let Some(o) = turn.output {
            attrs.insert("output".into(), json!(o));
        }
    }
}

/// Redacts common credential / bearer / API key patterns before persisting or forwarding traces.
pub fn redact_secrets_value(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secrets_str(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_secrets_value).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                let is_token_counter = kl.contains("token_count")
                    || kl.contains("_tokens")
                    || kl.contains("tokens")
                    || kl.contains("cached")
                    || kl.starts_with("gen_ai.usage.");
                let is_bool_presence_flag =
                    v.is_boolean() && (kl.ends_with("_present") || kl.ends_with("_enabled"));
                if !is_token_counter
                    && !is_bool_presence_flag
                    && !v.is_number()
                    && (kl.contains("secret")
                        || kl.contains("password")
                        || kl.contains("token")
                        || kl.contains("api_key")
                        || kl.contains("apikey")
                        || kl == "authorization")
                {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                    continue;
                }
                out.insert(k.clone(), redact_secrets_value(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn redact_secrets_str(input: &str) -> String {
    let mut s = input.to_string();
    for prefix in [
        "sk-ant-", "sk-proj-", "sk-lf-", "pk-lf-", "sk-", "ghp_", "gho_", "xoxb-", "xoxp-",
        "AIza", "Bearer ", "Basic ",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = s[search_from..].find(prefix) {
            let start = search_from + rel;
            let token_start = start + prefix.len();
            let rest = &s[token_start..];
            let token_len = rest
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && *b != b'"' && *b != b'\'' && *b != b',')
                .count();
            if token_len >= 8 && !rest[..token_len].contains("[REDACTED]") {
                let end = token_start + token_len;
                let replacement = format!("{prefix}[REDACTED]");
                s.replace_range(start..end, &replacement);
                search_from = start + replacement.len();
            } else {
                search_from = token_start + token_len;
            }
        }
    }
    if s.len() > 4096 {
        let mut end = 4096;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("…");
    }
    s
}

/// Normalizes a raw hook payload (from Claude Code, Codex, OpenCode, Antigravity `agy`,
/// Grok CLI, or Cursor CLI) into a unified `trace.ingest` JSON params object.
pub fn normalize_hook_payload(
    harness: &str,
    event_hint: Option<&str>,
    seat_id: Option<&str>,
    raw_stdin: &str,
) -> Value {
    let parsed: Value = serde_json::from_str(raw_stdin.trim()).unwrap_or_else(|_| {
        if raw_stdin.trim().is_empty() {
            json!({})
        } else {
            json!({ "raw": raw_stdin.trim() })
        }
    });

    let event = event_hint
        .filter(|s| !s.trim().is_empty())
        .or_else(|| parsed["hook_event_name"].as_str())
        .or_else(|| parsed["event"].as_str())
        .or_else(|| parsed["type"].as_str())
        .unwrap_or("hook")
        .to_string();

    let session_id = parsed["conversationId"]
        .as_str()
        .or_else(|| parsed["conversation_id"].as_str())
        .or_else(|| parsed["session_id"].as_str())
        .or_else(|| parsed["sessionId"].as_str())
        .or_else(|| parsed["properties"]["sessionID"].as_str())
        .or_else(|| parsed["trace_id"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);

    let transcript_path = parsed["transcriptPath"]
        .as_str()
        .or_else(|| parsed["transcript_path"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);

    // Grok Build invokes `~/.claude/settings.json` hooks; detect early on SessionStart /
    // UserPromptSubmit / PreToolUse / Stop via transcript_path, `~/.grok/agent-host/sessions/<id>`,
    // or parent process ancestry so ALL Grok spans are attributed to `grok` and pair cleanly.
    let harness = if harness.eq_ignore_ascii_case("claude")
        && is_grok_invocation(transcript_path.as_deref(), session_id.as_deref(), true)
    {
        "grok"
    } else {
        harness
    };

    let trace_id = session_id
        .as_deref()
        .map(|sid| format!("tr_{}", &sha256_hex(format!("{harness}:{sid}").as_bytes())[..24]))
        .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::now_v7().simple()));

    let tool_name = parsed["tool_name"]
        .as_str()
        .or_else(|| parsed["toolName"].as_str())
        .or_else(|| parsed["tool"].as_str())
        .or_else(|| parsed["name"].as_str())
        .or_else(|| parsed["properties"]["tool"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);

    let event_l = event.to_ascii_lowercase();
    let kind = if tool_name.is_some()
        || event_l.contains("tool")
        || event_l.contains("shell")
        || event_l.contains("file")
    {
        "tool"
    } else if event_l.contains("session")
        || event_l.contains("start")
        || event_l.contains("stop")
        || event_l.contains("idle")
    {
        "session"
    } else if event_l.contains("prompt") || event_l.contains("invocation") || event_l.contains("turn") {
        "turn"
    } else {
        "hook"
    };

    let name = match &tool_name {
        Some(tn) => format!("tool.{tn}"),
        None => format!("{harness}.{event}"),
    };

    let err_val = parsed
        .get("error")
        .or_else(|| parsed.get("stderr"))
        .or_else(|| parsed.get("errorMessage"))
        .or_else(|| parsed.get("error_message"))
        .filter(|v| !v.is_null() && v.as_str() != Some(""));

    let status = if err_val.is_some()
        || parsed["is_error"].as_bool() == Some(true)
        || event_l.contains("error")
        || event_l.contains("fail")
    {
        "error"
    } else if matches!(
        event_l.as_str(),
        "preinvocation" | "pretooluse" | "tool.execute.before" | "beforeshellexecution"
    ) {
        "running"
    } else {
        "ok"
    };

    let latency_ms = parsed["latency_ms"]
        .as_i64()
        .or_else(|| parsed["duration_ms"].as_i64())
        .or_else(|| parsed["durationMs"].as_i64())
        .or_else(|| parsed["elapsed_ms"].as_i64());
    let mut input_tokens = parsed["input_tokens"]
        .as_i64()
        .or_else(|| parsed["inputTokens"].as_i64())
        .or_else(|| parsed["usage"]["input_tokens"].as_i64())
        .or_else(|| parsed["usage"]["prompt_tokens"].as_i64())
        .or_else(|| parsed["tokens"]["input"].as_i64());
    let mut output_tokens = parsed["output_tokens"]
        .as_i64()
        .or_else(|| parsed["outputTokens"].as_i64())
        .or_else(|| parsed["usage"]["output_tokens"].as_i64())
        .or_else(|| parsed["usage"]["completion_tokens"].as_i64())
        .or_else(|| parsed["tokens"]["output"].as_i64());
    let mut cache_read_tokens = parsed["cache_read_tokens"]
        .as_i64()
        .or_else(|| parsed["cacheReadTokens"].as_i64())
        .or_else(|| parsed["cached_input_tokens"].as_i64())
        .or_else(|| parsed["usage"]["cache_read_input_tokens"].as_i64())
        .or_else(|| parsed["usage"]["cached_tokens"].as_i64())
        .or_else(|| parsed["tokens"]["cache_read"].as_i64());
    let mut cache_write_tokens = parsed["cache_write_tokens"]
        .as_i64()
        .or_else(|| parsed["cacheWriteTokens"].as_i64())
        .or_else(|| parsed["cache_creation_input_tokens"].as_i64())
        .or_else(|| parsed["usage"]["cache_creation_input_tokens"].as_i64())
        .or_else(|| parsed["tokens"]["cache_write"].as_i64());
    let mut cost_usd = parsed["cost_usd"]
        .as_f64()
        .or_else(|| parsed["costUsd"].as_f64())
        .or_else(|| parsed["cost"].as_f64())
        .or_else(|| parsed["usage"]["cost_usd"].as_f64());
    let mut model = parsed["model"]
        .as_str()
        .or_else(|| parsed["model_id"].as_str())
        .or_else(|| parsed["modelId"].as_str())
        .or_else(|| parsed["gen_ai.request.model"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);

    let prompt = parsed["prompt"]
        .as_str()
        .or_else(|| parsed["user_prompt"].as_str())
        .or_else(|| parsed["userPrompt"].as_str())
        .or_else(|| parsed["message"].as_str())
        .or_else(|| parsed["query"].as_str())
        .or_else(|| if kind != "tool" { parsed["input"].as_str() } else { None })
        .filter(|s| !s.trim().is_empty())
        .map(redact_secrets_str);

    let output = parsed["output"]
        .as_str()
        .or_else(|| parsed["last_assistant_message"].as_str())
        .or_else(|| parsed["lastAssistantMessage"].as_str())
        .or_else(|| parsed["response"].as_str())
        .or_else(|| parsed["assistant_response"].as_str())
        .or_else(|| parsed["assistantResponse"].as_str())
        .or_else(|| parsed["content"].as_str())
        .or_else(|| parsed["result"].as_str())
        .or_else(|| parsed["text"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(redact_secrets_str);

    let mut attrs = Map::new();
    attrs.insert("harness".into(), json!(harness));
    attrs.insert("event".into(), json!(event));
    if let Some(ref sid) = session_id {
        attrs.insert("conversation_id".into(), json!(sid));
        attrs.insert("session_id".into(), json!(sid));
    }
    if let Some(ref tp) = transcript_path {
        attrs.insert("transcript_path".into(), json!(tp));
    }
    if let Some(ref tn) = tool_name {
        attrs.insert("tool_name".into(), json!(tn));
    }
    if let Some(cwd) = parsed["cwd"].as_str() {
        attrs.insert("cwd".into(), json!(cwd));
    }
    if let Some(ref p) = prompt {
        attrs.insert("prompt".into(), json!(p));
    }
    if let Some(ref o) = output {
        attrs.insert("output".into(), json!(o));
    }
    if let Some(ti) = parsed
        .get("tool_input")
        .or_else(|| parsed.get("toolInput"))
        .or_else(|| parsed.get("arguments"))
        .or_else(|| parsed.get("args"))
        .or_else(|| if kind == "tool" { parsed.get("input") } else { None })
        .filter(|v| !v.is_null())
    {
        attrs.insert("tool_input".into(), redact_secrets_value(ti));
    }
    if let Some(to) = parsed
        .get("tool_output")
        .or_else(|| parsed.get("toolOutput"))
        .or_else(|| parsed.get("tool_response"))
        .or_else(|| parsed.get("toolResponse"))
        .or_else(|| parsed.get("stdout"))
        .filter(|v| !v.is_null())
    {
        attrs.insert("tool_output".into(), redact_secrets_value(to));
    }
    if let Some(err) = err_val {
        attrs.insert("error".into(), redact_secrets_value(err));
    }

    // For AGY PostInvocation / Stop: read exact turn metrics, model, prompt & output from transcript.jsonl
    if harness.eq_ignore_ascii_case("agy")
        && matches!(event_l.as_str(), "postinvocation" | "stop" | "sessionend")
        && let Some(turn) = read_latest_agy_turn(
            transcript_path.as_deref().map(Path::new),
            session_id.as_deref(),
        )
    {
        if input_tokens.is_none() && turn.input_tokens > 0 {
            input_tokens = Some(turn.input_tokens);
        }
        if output_tokens.is_none() && turn.output_tokens > 0 {
            output_tokens = Some(turn.output_tokens);
        }
        if cache_read_tokens.is_none() && turn.cache_read_tokens > 0 {
            cache_read_tokens = Some(turn.cache_read_tokens);
        }
        if model.is_none() {
            model = turn.model.clone();
        }
        if let Some(cid) = turn.conversation_id {
            attrs.entry("conversation_id".to_string()).or_insert_with(|| json!(cid));
            attrs.entry("session_id".to_string()).or_insert_with(|| json!(cid));
        }
        if turn.tool_calls > 0 {
            attrs.insert("tool_calls".into(), json!(turn.tool_calls));
        }
        if turn.turn_steps > 0 {
            attrs.insert("turn_steps".into(), json!(turn.turn_steps));
        }
        if !attrs.contains_key("prompt")
            && let Some(p) = turn.prompt
        {
            attrs.insert("prompt".into(), json!(p));
        }
        if !attrs.contains_key("output")
            && let Some(o) = turn.output
        {
            attrs.insert("output".into(), json!(o));
        }
    }

    // For Grok Build Stop / PostInvocation: parse Grok JSONL transcript + `~/.grok/agent-host/sessions/<sid>/usage.json`
    if harness.eq_ignore_ascii_case("grok")
        && matches!(event_l.as_str(), "postinvocation" | "stop" | "sessionend")
    {
        if let Some(ref tp) = transcript_path
            && let Some(turn) = read_latest_grok_turn(Path::new(tp))
        {
            if input_tokens.is_none() && turn.input_tokens > 0 {
                input_tokens = Some(turn.input_tokens);
            }
            if output_tokens.is_none() && turn.output_tokens > 0 {
                output_tokens = Some(turn.output_tokens);
            }
            if cache_read_tokens.is_none() && turn.cache_read_tokens > 0 {
                cache_read_tokens = Some(turn.cache_read_tokens);
            }
            if cache_write_tokens.is_none() && turn.cache_write_tokens > 0 {
                cache_write_tokens = Some(turn.cache_write_tokens);
            }
            if model.is_none() {
                model = turn.model.clone();
            }
            if turn.tool_calls > 0 {
                attrs.insert("tool_calls".into(), json!(turn.tool_calls));
            }
            if turn.turn_steps > 0 {
                attrs.insert("turn_steps".into(), json!(turn.turn_steps));
            }
            if !attrs.contains_key("prompt")
                && let Some(p) = turn.prompt
            {
                attrs.insert("prompt".into(), json!(p));
            }
            if !attrs.contains_key("output")
                && let Some(o) = turn.output
            {
                attrs.insert("output".into(), json!(o));
            }
        }
        if let Some(ref sid) = session_id
            && let Some(usage) = read_grok_usage_json(sid)
        {
            if model.is_none() {
                model = usage.model.clone();
            }
            if input_tokens.is_none() && usage.input_tokens > 0 {
                input_tokens = Some(usage.input_tokens);
            }
            if output_tokens.is_none() && usage.output_tokens > 0 {
                output_tokens = Some(usage.output_tokens);
            }
            if cache_read_tokens.is_none() && usage.cache_read_tokens > 0 {
                cache_read_tokens = Some(usage.cache_read_tokens);
            }
            if cache_write_tokens.is_none() && usage.cache_write_tokens > 0 {
                cache_write_tokens = Some(usage.cache_write_tokens);
            }
            if usage.reasoning_tokens > 0 {
                attrs.insert("reasoning_tokens".into(), json!(usage.reasoning_tokens));
            }
        }
    }

    // For Claude Code Stop / PostInvocation: parse Claude JSONL transcript for model, tokens, cache, output & cost.
    // Claude Code occasionally flushes the final assistant text + cost-state ~50ms after Stop fires,
    // so retry once after 80ms if output or cost_usd isn't flushed yet.
    if harness.eq_ignore_ascii_case("claude")
        && matches!(event_l.as_str(), "postinvocation" | "stop" | "sessionend")
        && let Some(ref tp) = transcript_path
    {
        let mut maybe_turn = read_latest_claude_turn(Path::new(tp));
        let needs_settle = maybe_turn
            .as_ref()
            .is_none_or(|t| t.output.is_none() || t.cost_usd.is_none());
        if needs_settle {
            std::thread::sleep(Duration::from_millis(80));
            if let Some(fresh) = read_latest_claude_turn(Path::new(tp)) {
                maybe_turn = Some(fresh);
            }
        }
        if let Some(turn) = maybe_turn {
            if input_tokens.is_none() && turn.input_tokens > 0 {
                input_tokens = Some(turn.input_tokens);
            }
            if output_tokens.is_none() && turn.output_tokens > 0 {
                output_tokens = Some(turn.output_tokens);
            }
            if cache_read_tokens.is_none() && turn.cache_read_tokens > 0 {
                cache_read_tokens = Some(turn.cache_read_tokens);
            }
            if cache_write_tokens.is_none() && turn.cache_write_tokens > 0 {
                cache_write_tokens = Some(turn.cache_write_tokens);
            }
            if model.is_none() {
                model = turn.model.clone();
            }
            if cost_usd.is_none_or(|c| c <= 0.0)
                && let Some(c) = turn.cost_usd
                && c > 0.0
            {
                cost_usd = Some(c);
            }
            if turn.tool_calls > 0 {
                attrs.insert("tool_calls".into(), json!(turn.tool_calls));
            }
            if turn.turn_steps > 0 {
                attrs.insert("turn_steps".into(), json!(turn.turn_steps));
            }
            if !attrs.contains_key("prompt")
                && let Some(p) = turn.prompt
            {
                attrs.insert("prompt".into(), json!(p));
            }
            if !attrs.contains_key("output")
                && let Some(o) = turn.output
            {
                attrs.insert("output".into(), json!(o));
            }
        }
    }

    if let Some(ref m) = model {
        attrs.insert("gen_ai.request.model".into(), json!(m));
        attrs.insert("model".into(), json!(m));
    }
    if let Some(cr) = cache_read_tokens {
        attrs.insert("cache_read_tokens".into(), json!(cr));
        attrs.insert("cached_input_tokens".into(), json!(cr));
    }
    if let Some(cw) = cache_write_tokens {
        attrs.insert("cache_write_tokens".into(), json!(cw));
        attrs.insert("cache_creation_input_tokens".into(), json!(cw));
    }

    // Auto-calculate cost_usd when token counts are present and cost is absent/zero
    if cost_usd.is_none_or(|c| c <= 0.0) {
        cost_usd = estimate_cost_usd_full(
            model.as_deref(),
            Some(harness),
            input_tokens.unwrap_or(0),
            cache_read_tokens.unwrap_or(0),
            cache_write_tokens.unwrap_or(0),
            output_tokens.unwrap_or(0),
        );
    }

    json!({
        "trace_id": trace_id,
        "seat_id": seat_id,
        "agent": harness,
        "kind": kind,
        "name": name,
        "status": status,
        "model": model,
        "latency_ms": latency_ms,
        "input_tokens": input_tokens,
        "cache_read_tokens": cache_read_tokens,
        "cache_write_tokens": cache_write_tokens,
        "output_tokens": output_tokens,
        "cost_usd": cost_usd,
        "attributes": Value::Object(attrs),
    })
}

/// Spawns the lightweight loopback-only OTLP/HTTP-JSON receiver (`POST /v1/traces`, `/v1/logs`,
/// `/v1/metrics`, `GET /healthz`). Never fails daemon startup if the preferred port is occupied.
pub fn spawn_otlp_ingest_server(
    store: Arc<Mutex<Storage>>,
    bridge: Arc<TraceBridgeRuntime>,
    pty: PtyManager,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (enabled, pref_port) = {
            let st = store.lock().unwrap();
            (st.otlp_ingest_enabled(), st.otlp_ingest_port())
        };
        if !enabled {
            bridge.set_ingest_bind(None);
            return;
        }
        // Try configured port, then unprivileged fallback ports — NEVER block daemon startup!
        let candidates = [pref_port, 14318, 24318];
        let mut bound_listener = None;
        for port in candidates {
            let addr = format!("127.0.0.1:{port}");
            if let Ok(l) = TcpListener::bind(&addr).await {
                bridge.set_ingest_bind(Some(addr.clone()));
                // Configure non-overriding OTLP defaults on PtyManager so every PTY pane
                // can export OTLP traces seamlessly without blocking custom user OTLP config.
                pty.set_default_env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{addr}"));
                pty.set_default_env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
                pty.set_default_env("OTEL_TRACES_EXPORTER", "otlp");
                pty.set_default_env("OTEL_LOGS_EXPORTER", "otlp");
                pty.set_default_env("CLAUDE_CODE_ENABLE_TELEMETRY", "1");
                bound_listener = Some(l);
                break;
            }
        }
        let Some(listener) = bound_listener else {
            bridge.set_ingest_bind(None);
            return;
        };

        let otlp_conn_sem = Arc::new(tokio::sync::Semaphore::new(64));
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        let Ok(permit) = otlp_conn_sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let st = store.clone();
                        let br = bridge.clone();
                        let pty_ref = pty.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_otlp_http(stream, st, br, pty_ref).await;
                        });
                    }
                }
            }
        }
        bridge.set_ingest_bind(None);
    })
}

async fn handle_otlp_http(
    stream: TcpStream,
    store: Arc<Mutex<Storage>>,
    bridge: Arc<TraceBridgeRuntime>,
    pty: PtyManager,
) {
    // Bound entire request read + handling + response write to 10s (blocks slowloris slot exhaustion).
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        handle_otlp_http_inner(stream, store, bridge, pty),
    )
    .await;
}

async fn handle_otlp_http_inner(
    mut stream: TcpStream,
    store: Arc<Mutex<Storage>>,
    bridge: Arc<TraceBridgeRuntime>,
    pty: PtyManager,
) {
    const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
    const MAX_HEADER_BYTES: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_length: usize = 0;

    // Read HTTP headers + body (16 KiB header cap, 4 MiB body cap, incremental O(N) header scan)
    loop {
        let n = match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            stream.read(&mut tmp),
        )
        .await
        {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(n)) => n,
        };
        let prev_len = buf.len();
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            let scan_from = prev_len.saturating_sub(3);
            if let Some(rel_pos) = buf[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
                let pos = scan_from + rel_pos;
                if pos > MAX_HEADER_BYTES {
                    let _ = write_http_json(
                        &mut stream,
                        431,
                        &json!({ "error": "request header fields too large" }),
                    )
                    .await;
                    return;
                }
                header_end = Some(pos + 4);
                let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                for line in hdr_str.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        let parsed_cl = v.trim().parse::<usize>().unwrap_or(usize::MAX);
                        if parsed_cl > MAX_BODY_BYTES {
                            let _ = write_http_json(
                                &mut stream,
                                413,
                                &json!({ "error": "payload too large" }),
                            )
                            .await;
                            return;
                        }
                        content_length = parsed_cl;
                    }
                }
            } else if buf.len() > MAX_HEADER_BYTES {
                let _ = write_http_json(
                    &mut stream,
                    431,
                    &json!({ "error": "request header fields too large" }),
                )
                .await;
                return;
            }
        }
        if let Some(he) = header_end
            && let Some(total_needed) = he.checked_add(content_length)
            && buf.len() >= total_needed
        {
            break;
        }
        if buf.len() > MAX_BODY_BYTES + 16 * 1024 {
            let _ = write_http_json(&mut stream, 413, &json!({ "error": "payload too large" })).await;
            return;
        }
    }

    let Some(he) = header_end else {
        return;
    };
    let head = String::from_utf8_lossy(&buf[..he]);
    let first_line = head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    // Block cross-origin browser CSRF & DNS-rebinding against loopback OTLP ingest:
    // reject requests carrying an Origin header or non-loopback Host header.
    let mut has_origin = false;
    let mut host_hdr: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut is_proxied_or_remote = stream
        .peer_addr()
        .map(|a| !a.ip().is_loopback())
        .unwrap_or(true);
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "origin" if !val.is_empty() => has_origin = true,
                "host" => host_hdr = Some(val.to_ascii_lowercase()),
                "content-type" => content_type = Some(val.to_ascii_lowercase()),
                "x-forwarded-for"
                | "forwarded"
                | "cf-connecting-ip"
                | "x-real-ip"
                | "x-lattice-mesh-peer"
                    if !val.is_empty() =>
                {
                    is_proxied_or_remote = true;
                }
                "x-lattice-mesh-remote"
                    if matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on") =>
                {
                    is_proxied_or_remote = true;
                }
                _ => {}
            }
        }
    }
    if has_origin {
        let _ = write_http_json(&mut stream, 403, &json!({ "error": "cross-origin OTLP rejected" })).await;
        return;
    }
    let Some(ref h) = host_hdr else {
        let _ = write_http_json(&mut stream, 400, &json!({ "error": "missing Host header" })).await;
        return;
    };
    let host_only = h
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
        .unwrap_or_else(|| h.split(':').next().unwrap_or(""));
    if !matches!(host_only, "127.0.0.1" | "localhost" | "::1") {
        let _ = write_http_json(&mut stream, 403, &json!({ "error": "invalid Host header" })).await;
        return;
    }
    if is_proxied_or_remote && path != "/healthz" {
        let traces_allowed = store
            .lock()
            .ok()
            .and_then(|st| st.get_mesh_policy().ok())
            .map(|p| p.traces_evals_expose)
            .unwrap_or(false);
        if !traces_allowed {
            let _ = write_http_json(
                &mut stream,
                403,
                &json!({
                    "error": "OTLP ingest disabled by local policy (traces_evals_expose=off)",
                    "policy_key": "traces_evals_expose",
                }),
            )
            .await;
            return;
        }
    }

    let body_end = he
        .checked_add(content_length)
        .map(|end| buf.len().min(end))
        .unwrap_or(he);
    let body_bytes = &buf[he..body_end];

    if method == "GET" && path == "/healthz" {
        let _ = write_http_json(&mut stream, 200, &json!({ "ok": true, "receiver": "lattice-otlp-http" })).await;
        return;
    }

    if method != "POST" {
        let _ = write_http_json(&mut stream, 405, &json!({ "error": "method not allowed" })).await;
        return;
    }
    // Allowlist Content-Type so browsers cannot issue simple preflightless CSRF POSTs (including omitted Content-Type)
    let ct_ok = content_type.as_deref().is_some_and(|ct| {
        ct.starts_with("application/json") || ct.starts_with("application/x-protobuf")
    });
    if !ct_ok {
        let _ = write_http_json(
            &mut stream,
            415,
            &json!({ "error": "Content-Type must be application/json or application/x-protobuf" }),
        )
        .await;
        return;
    }

    match path {
        "/v1/traces" => {
            let parsed: Value = match serde_json::from_slice(body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    // Graceful 200 partialSuccess for unsupported protobuf until JSON is sent
                    let _ = write_http_json(
                        &mut stream,
                        200,
                        &json!({ "partialSuccess": { "errorMessage": "send OTEL_EXPORTER_OTLP_PROTOCOL=http/json for native Lattice OTLP ingestion" } }),
                    )
                    .await;
                    return;
                }
            };
            let ingested = ingest_otlp_traces_json(&store, &bridge, Some(&pty), &parsed);
            let _ = write_http_json(&mut stream, 200, &json!({ "ingested": ingested })).await;
        }
        "/v1/logs" => {
            let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}));
            let ingested = ingest_otlp_logs_json(&store, &bridge, &parsed);
            let _ = write_http_json(&mut stream, 200, &json!({ "ingested": ingested })).await;
        }
        "/v1/metrics" => {
            let _ = write_http_json(&mut stream, 200, &json!({})).await;
        }
        _ => {
            let _ = write_http_json(&mut stream, 404, &json!({ "error": "not found" })).await;
        }
    }
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

fn otlp_attrs_to_map(attrs: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(arr) = attrs.and_then(|v| v.as_array()) else {
        return out;
    };
    for kv in arr {
        let Some(key) = kv.get("key").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(vobj) = kv.get("value").and_then(|v| v.as_object()) else {
            continue;
        };
        let val = if let Some(s) = vobj.get("stringValue").and_then(|v| v.as_str()) {
            Value::String(s.to_string())
        } else if let Some(i) = vobj.get("intValue") {
            if let Some(n) = i.as_i64() {
                json!(n)
            } else if let Some(s) = i.as_str().and_then(|x| x.parse::<i64>().ok()) {
                json!(s)
            } else {
                i.clone()
            }
        } else if let Some(d) = vobj.get("doubleValue").and_then(|v| v.as_f64()) {
            json!(d)
        } else if let Some(b) = vobj.get("boolValue").and_then(|v| v.as_bool()) {
            json!(b)
        } else {
            Value::Object(vobj.clone())
        };
        out.insert(key.to_string(), val);
    }
    out
}

fn parse_unix_nano(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn parse_i64_val(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    val.as_i64()
        .or_else(|| val.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| val.as_f64().map(|f| f.round() as i64))
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn normalize_otlp_harness(raw: &str) -> String {
    let l = raw.trim().to_ascii_lowercase();
    if l == "codex" || l.starts_with("codex_") || l.starts_with("codex-") {
        "codex".to_string()
    } else if l == "claude" || l.starts_with("claude_") || l.starts_with("claude-") {
        "claude".to_string()
    } else if l == "opencode" || l.starts_with("opencode_") || l.starts_with("opencode-") {
        "opencode".to_string()
    } else if l == "agy" || l.contains("antigravity") {
        "agy".to_string()
    } else if l == "grok" || l.starts_with("grok_") || l.starts_with("grok-") {
        "grok".to_string()
    } else if l == "cursor" || l.starts_with("cursor") {
        "cursor-agent".to_string()
    } else if l.is_empty() {
        "otlp".to_string()
    } else {
        raw.trim().to_string()
    }
}

const MAX_OTLP_ITEMS_PER_POST: usize = 512;

fn ingest_otlp_traces_json(
    store: &Arc<Mutex<Storage>>,
    bridge: &Arc<TraceBridgeRuntime>,
    pty: Option<&PtyManager>,
    payload: &Value,
) -> usize {
    let Some(resource_spans) = payload.get("resourceSpans").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut count = 0usize;
    'outer: for rs in resource_spans {
        let res_attrs = otlp_attrs_to_map(rs.get("resource").and_then(|r| r.get("attributes")));
        let service_name = res_attrs
            .get("service.name")
            .and_then(|v| v.as_str())
            .unwrap_or("otlp");
        let Some(scope_spans) = rs.get("scopeSpans").and_then(|v| v.as_array()) else {
            continue;
        };
        for ss in scope_spans {
            let Some(spans) = ss.get("spans").and_then(|v| v.as_array()) else {
                continue;
            };
            for sp in spans {
                if count >= MAX_OTLP_ITEMS_PER_POST {
                    break 'outer;
                }
                let mut attrs = otlp_attrs_to_map(sp.get("attributes"));
                for (k, v) in &res_attrs {
                    attrs.entry(k.clone()).or_insert_with(|| v.clone());
                }
                let trace_id = sp
                    .get("traceId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::now_v7().simple()));
                let parent_span_id = sp
                    .get("parentSpanId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let name = sp
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("otlp.span");
                let start_ns = parse_unix_nano(sp.get("startTimeUnixNano"));
                let end_ns = parse_unix_nano(sp.get("endTimeUnixNano"));
                let latency_ms = match (start_ns, end_ns) {
                    (Some(s), Some(e)) if e >= s => Some((e - s) / 1_000_000),
                    _ => None,
                };
                let status = if sp
                    .get("status")
                    .and_then(|s| s.get("code"))
                    .and_then(|c| c.as_i64())
                    == Some(2)
                {
                    "error"
                } else {
                    "ok"
                };
                let raw_harness = attrs
                    .get("harness")
                    .or_else(|| attrs.get("gen_ai.system"))
                    .or_else(|| attrs.get("gen_ai.provider.name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(service_name);
                let harness = normalize_otlp_harness(raw_harness);
                attrs.insert("harness".to_string(), json!(harness));
                let mut seat_id = attrs
                    .get("lattice.seat_id")
                    .or_else(|| attrs.get("lattice.pane"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                // Guard against shared background services (e.g. `opencode serve --service`) inheriting
                // a closed pane's `OTEL_RESOURCE_ATTRIBUTES=lattice.seat_id=...` forever: if the seat is
                // no longer alive in PtyManager, strip the stale seat tag!
                let mut came_from_dead_seat = false;
                if let (Some(sid), Some(pty_mgr)) = (seat_id.as_deref(), pty)
                    && !pty_mgr.is_alive(sid)
                {
                    came_from_dead_seat = true;
                    seat_id = None;
                    attrs.remove("lattice.seat_id");
                    attrs.remove("lattice.pane");
                }
                let input_tokens = attrs
                    .get("gen_ai.usage.input_tokens")
                    .or_else(|| attrs.get("input_tokens"))
                    .and_then(|v| v.as_i64());
                let output_tokens = attrs
                    .get("gen_ai.usage.output_tokens")
                    .or_else(|| attrs.get("output_tokens"))
                    .and_then(|v| v.as_i64());
                let cache_read_tokens = attrs
                    .get("gen_ai.usage.cache_read_input_tokens")
                    .or_else(|| attrs.get("gen_ai.usage.cached_tokens"))
                    .or_else(|| attrs.get("cache_read_tokens"))
                    .or_else(|| attrs.get("cached_input_tokens"))
                    .and_then(|v| v.as_i64());
                if let Some(cr) = cache_read_tokens {
                    attrs
                        .entry("cache_read_tokens".to_string())
                        .or_insert_with(|| json!(cr));
                    attrs
                        .entry("cached_input_tokens".to_string())
                        .or_insert_with(|| json!(cr));
                }
                let model = attrs
                    .get("gen_ai.request.model")
                    .or_else(|| attrs.get("gen_ai.response.model"))
                    .or_else(|| attrs.get("model"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                if let Some(ref m) = model {
                    attrs
                        .entry("model".to_string())
                        .or_insert_with(|| json!(m));
                }
                let cache_write_tokens = attrs
                    .get("gen_ai.usage.cache_creation_input_tokens")
                    .or_else(|| attrs.get("cache_write_tokens"))
                    .or_else(|| attrs.get("cache_creation_input_tokens"))
                    .or_else(|| attrs.get("cache_creation_5m_tokens"))
                    .and_then(|v| v.as_i64());
                if let Some(cw) = cache_write_tokens {
                    attrs
                        .entry("cache_write_tokens".to_string())
                        .or_insert_with(|| json!(cw));
                }
                let raw_cost = attrs
                    .get("gen_ai.usage.cost")
                    .or_else(|| attrs.get("cost_usd"))
                    .and_then(|v| v.as_f64());
                let cost_usd = if raw_cost.is_some_and(|c| c > 0.0) {
                    raw_cost
                } else {
                    estimate_cost_usd_full(
                        model.as_deref(),
                        Some(&harness),
                        input_tokens.unwrap_or(0),
                        cache_read_tokens.unwrap_or(0),
                        cache_write_tokens.unwrap_or(0),
                        output_tokens.unwrap_or(0),
                    )
                };
                let kind = if attrs.contains_key("gen_ai.tool.name") || name.contains("tool") {
                    "tool"
                } else if input_tokens.is_some() || output_tokens.is_some() {
                    "llm"
                } else {
                    "agent"
                };
                // Filter out noisy internal loopback HTTP polling, local provider probes, and Effect SDK
                // background housekeeping spans (e.g. OpenCode 2.6 `Credential.list`,
                // `Integration.connection.active`, `PersistentPty.daemon.wait`) that carry zero LLM/tool
                // telemetry and otherwise flood local_traces — plus background `agent` spans leaking from
                // dead/closed seats inherited by shared daemon services.
                if kind == "agent" {
                    let is_local_provider_probe = matches!(
                        name,
                        "LocalProviderPlugin.discover" | "LocalProviderPlugin.refresh"
                    ) || (name == "GET"
                        && attrs
                            .get("server.address")
                            .and_then(|v| v.as_str())
                            .is_some_and(|a| a == "127.0.0.1" || a == "localhost")
                        && attrs
                            .get("server.port")
                            .and_then(|v| v.as_i64())
                            .is_some_and(|p| matches!(p, 1234 | 11434 | 8000 | 8080)));
                    let is_effect_internal_micro_span = status == "ok"
                        && model.is_none()
                        && !attrs.contains_key("gen_ai.operation.name")
                        && attrs
                            .get("telemetry.sdk.name")
                            .and_then(|v| v.as_str())
                            .is_some_and(|sdk| sdk.eq_ignore_ascii_case("effect"));
                    let is_effect_housekeeping = is_effect_internal_micro_span
                        || (status == "ok"
                            && model.is_none()
                            && (name.starts_with("Credential.")
                                || name.starts_with("Integration.")
                                || name.starts_with("Auth.")
                                || name.starts_with("Config.")
                                || name.starts_with("Project.")
                                || name.starts_with("Provider.")
                                || name.starts_with("Health.")
                                || name.starts_with("Metrics.")
                                || name.starts_with("Storage.")
                                || name.starts_with("Database.")
                                || name.starts_with("Migration.")
                                || matches!(
                                    name,
                                    "Session.list" | "Session.get" | "Mcp.status" | "Heartbeat"
                                )));
                    let is_loopback_poll = status == "ok"
                        && (name == "PersistentPty.daemon.wait"
                            || (matches!(name, "GET" | "POST" | "OPTIONS" | "HEAD")
                                && attrs
                                    .get("url.full")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|u| {
                                        (u.contains("127.0.0.1") || u.contains("localhost"))
                                            && (u.contains("/api/session/")
                                                || u.contains("/api/event")
                                                || u.contains("/api/health"))
                                    })));
                    if is_local_provider_probe
                        || is_effect_housekeeping
                        || is_loopback_poll
                        || (came_from_dead_seat && status == "ok" && model.is_none())
                    {
                        continue;
                    }
                }
                let redacted_attrs = redact_secrets_value(&Value::Object(attrs));
                let recorded = {
                    let mut st = store.lock().unwrap();
                    st.record_trace_span(
                        &trace_id,
                        parent_span_id,
                        None,
                        None,
                        None,
                        seat_id.as_deref(),
                        Some(&harness),
                        None,
                        kind,
                        name,
                        status,
                        latency_ms,
                        input_tokens,
                        output_tokens,
                        cost_usd,
                        &redacted_attrs,
                    )
                };
                if let Ok(span_id) = recorded {
                    count += 1;
                    spawn_forward_if_enabled(
                        store.clone(),
                        bridge.clone(),
                        json!({
                            "span_id": span_id,
                            "trace_id": trace_id,
                            "parent_span_id": parent_span_id,
                            "seat_id": seat_id,
                            "agent": harness,
                            "kind": kind,
                            "name": name,
                            "status": status,
                            "latency_ms": latency_ms,
                            "input_tokens": input_tokens,
                            "output_tokens": output_tokens,
                            "cost_usd": cost_usd,
                            "attributes": redacted_attrs,
                        }),
                    );
                }
            }
        }
    }
    count
}

fn ingest_otlp_logs_json(
    store: &Arc<Mutex<Storage>>,
    bridge: &Arc<TraceBridgeRuntime>,
    payload: &Value,
) -> usize {
    let Some(resource_logs) = payload.get("resourceLogs").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut count = 0usize;
    'outer: for rl in resource_logs {
        let res_attrs = otlp_attrs_to_map(rl.get("resource").and_then(|r| r.get("attributes")));
        let service_name = res_attrs
            .get("service.name")
            .and_then(|v| v.as_str())
            .unwrap_or("otlp");
        let harness = normalize_otlp_harness(service_name);
        let Some(scope_logs) = rl.get("scopeLogs").and_then(|v| v.as_array()) else {
            continue;
        };
        for sl in scope_logs {
            let Some(recs) = sl.get("logRecords").and_then(|v| v.as_array()) else {
                continue;
            };
            for rec in recs {
                if count >= MAX_OTLP_ITEMS_PER_POST {
                    break 'outer;
                }
                let mut attrs = otlp_attrs_to_map(rec.get("attributes"));
                for (k, v) in &res_attrs {
                    attrs.entry(k.clone()).or_insert_with(|| v.clone());
                }
                let name = attrs
                    .get("event.name")
                    .and_then(|v| v.as_str())
                    .or_else(|| rec.get("body").and_then(|b| b.get("stringValue")).and_then(|v| v.as_str()))
                    .unwrap_or("otlp.event")
                    .to_string();
                let conv_id = attrs
                    .get("conversation.id")
                    .or_else(|| attrs.get("conversation_id"))
                    .or_else(|| attrs.get("session.id"))
                    .or_else(|| attrs.get("session_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from);
                if let Some(ref cid) = conv_id {
                    attrs
                        .entry("conversation_id".to_string())
                        .or_insert_with(|| json!(cid));
                }
                let trace_id = rec
                    .get("traceId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '0'))
                    .map(String::from)
                    .or_else(|| {
                        conv_id.as_deref().map(|cid| {
                            format!(
                                "tr_{}",
                                &sha256_hex(format!("{harness}:{cid}").as_bytes())[..24]
                            )
                        })
                    })
                    .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::now_v7().simple()));
                let input_tokens = parse_i64_val(
                    attrs
                        .get("input_tokens")
                        .or_else(|| attrs.get("input_token_count"))
                        .or_else(|| attrs.get("gen_ai.usage.input_tokens")),
                );
                let output_tokens = parse_i64_val(
                    attrs
                        .get("output_tokens")
                        .or_else(|| attrs.get("output_token_count"))
                        .or_else(|| attrs.get("gen_ai.usage.output_tokens")),
                );
                let cache_read_tokens = parse_i64_val(
                    attrs
                        .get("cache_read_tokens")
                        .or_else(|| attrs.get("cached_input_tokens"))
                        .or_else(|| attrs.get("cached_token_count"))
                        .or_else(|| attrs.get("gen_ai.usage.cache_read_input_tokens")),
                );
                let cache_write_tokens = parse_i64_val(
                    attrs
                        .get("cache_write_tokens")
                        .or_else(|| attrs.get("cache_write_token_count"))
                        .or_else(|| attrs.get("cache_creation_input_tokens"))
                        .or_else(|| attrs.get("gen_ai.usage.cache_creation_input_tokens")),
                );
                if let Some(cr) = cache_read_tokens {
                    attrs.insert("cache_read_tokens".to_string(), json!(cr));
                    attrs.insert("cached_input_tokens".to_string(), json!(cr));
                }
                if let Some(cw) = cache_write_tokens {
                    attrs.insert("cache_write_tokens".to_string(), json!(cw));
                }
                let model = attrs
                    .get("model")
                    .or_else(|| attrs.get("slug"))
                    .or_else(|| attrs.get("gen_ai.request.model"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                if let Some(ref m) = model {
                    attrs
                        .entry("model".to_string())
                        .or_insert_with(|| json!(m));
                }
                let seat_id = attrs
                    .get("lattice.seat_id")
                    .or_else(|| attrs.get("lattice.pane"))
                    .or_else(|| res_attrs.get("lattice.seat_id"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let raw_cost = attrs.get("cost_usd").and_then(|v| v.as_f64());
                let cost_usd = if raw_cost.is_some_and(|c| c > 0.0) {
                    raw_cost
                } else {
                    estimate_cost_usd_full(
                        model.as_deref(),
                        Some(&harness),
                        input_tokens.unwrap_or(0),
                        cache_read_tokens.unwrap_or(0),
                        cache_write_tokens.unwrap_or(0),
                        output_tokens.unwrap_or(0),
                    )
                };
                let latency_ms = parse_i64_val(
                    attrs
                        .get("duration_ms")
                        .or_else(|| attrs.get("latency_ms"))
                        .or_else(|| attrs.get("ttft_ms")),
                );
                let kind = if input_tokens.is_some()
                    || output_tokens.is_some()
                    || name.contains("sse_event")
                    || name.contains("api_request")
                {
                    "llm"
                } else if name.contains("tool") {
                    "tool"
                } else if name.contains("user_prompt") || name.contains("turn") {
                    "turn"
                } else {
                    "event"
                };
                let status = if attrs.get("error").is_some()
                    || attrs
                        .get("http.response.status_code")
                        .and_then(|v| parse_i64_val(Some(v)))
                        .is_some_and(|c| c >= 400)
                {
                    "error"
                } else {
                    "ok"
                };
                attrs.insert("harness".to_string(), json!(harness));
                let redacted = redact_secrets_value(&Value::Object(attrs));
                let recorded = {
                    let mut st = store.lock().unwrap();
                    st.record_trace_span(
                        &trace_id,
                        None,
                        None,
                        None,
                        None,
                        seat_id.as_deref(),
                        Some(&harness),
                        None,
                        kind,
                        &name,
                        status,
                        latency_ms,
                        input_tokens,
                        output_tokens,
                        cost_usd,
                        &redacted,
                    )
                };
                if let Ok(span_id) = recorded {
                    count += 1;
                    spawn_forward_if_enabled(
                        store.clone(),
                        bridge.clone(),
                        json!({
                            "span_id": span_id,
                            "trace_id": trace_id,
                            "seat_id": seat_id,
                            "agent": harness,
                            "kind": kind,
                            "name": name,
                            "status": status,
                            "latency_ms": latency_ms,
                            "input_tokens": input_tokens,
                            "output_tokens": output_tokens,
                            "cost_usd": cost_usd,
                            "attributes": redacted,
                        }),
                    );
                }
            }
        }
    }
    count
}

static OTLP_FORWARD_SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

/// Asynchronously forwards a single redacted span in OTLP/HTTP-JSON format to Langfuse, Jaeger,
/// or any configured OTLP collector when `otlp_export_enabled == true`.
/// Bounded to 8 concurrent forwarders to prevent subprocess/socket fork-bombs under burst load.
pub fn spawn_forward_if_enabled(
    store: Arc<Mutex<Storage>>,
    bridge: Arc<TraceBridgeRuntime>,
    span: Value,
) -> bool {
    // Always check live online trace EvalTargets (independent of OTLP export!)
    let _ = bridge.dispatch_live_eval(&span);

    let (enabled, endpoint, headers_raw) = {
        let st = store.lock().unwrap();
        (
            st.otlp_export_enabled(),
            st.otlp_export_endpoint(),
            st.otlp_export_headers(),
        )
    };
    if !enabled || endpoint.is_empty() {
        return false;
    }
    let sem = OTLP_FORWARD_SEM
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(8)))
        .clone();
    let Ok(permit) = sem.try_acquire_owned() else {
        return false;
    };
    tokio::spawn(async move {
        let _permit = permit;
        let otlp_body = build_otlp_export_payload(&span);
        let ingest_port = ingest_port_from_bind(bridge.ingest_bind().as_deref());
        match post_otlp_json(&endpoint, &headers_raw, &otlp_body, ingest_port).await {
            Ok(()) => bridge.record_forward_ok(),
            Err(e) => bridge.record_forward_err(e),
        }
    });
    true
}

fn hex_id(raw: &str, hex_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() >= hex_len {
        return cleaned[..hex_len].to_string();
    }
    let h = sha256_hex(raw.as_bytes());
    h[..hex_len].to_string()
}

/// Converts a Lattice trace span into a standard OTLP/HTTP-JSON `ExportTraceServiceRequest`
/// compatible with Jaeger (`/v1/traces`), Langfuse (`/api/public/otel/v1/traces`), and OTel Collector.
pub fn build_otlp_export_payload(span: &Value) -> Value {
    let trace_id_hex = hex_id(span["trace_id"].as_str().unwrap_or("lattice"), 32);
    let span_id_hex = hex_id(span["span_id"].as_str().unwrap_or("span"), 16);
    let parent_hex = span["parent_span_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|p| hex_id(p, 16));
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let dur_ns = (span["latency_ms"].as_i64().unwrap_or(1).max(0) as u64) * 1_000_000;
    let start_ns = now_ns.saturating_sub(dur_ns);

    let mut otlp_attrs = Vec::new();
    let push_str = |vec: &mut Vec<Value>, k: &str, v: &str| {
        vec.push(json!({ "key": k, "value": { "stringValue": v } }));
    };
    if let Some(a) = span["agent"].as_str() {
        push_str(&mut otlp_attrs, "gen_ai.system", a);
        push_str(&mut otlp_attrs, "lattice.agent", a);
    }
    if let Some(k) = span["kind"].as_str() {
        push_str(&mut otlp_attrs, "lattice.kind", k);
    }
    if let Some(sid) = span["seat_id"].as_str() {
        push_str(&mut otlp_attrs, "lattice.seat_id", sid);
    }
    if let Some(in_tok) = span["input_tokens"].as_i64() {
        otlp_attrs.push(json!({ "key": "gen_ai.usage.input_tokens", "value": { "intValue": in_tok.to_string() } }));
    }
    if let Some(out_tok) = span["output_tokens"].as_i64() {
        otlp_attrs.push(json!({ "key": "gen_ai.usage.output_tokens", "value": { "intValue": out_tok.to_string() } }));
    }
    if let Some(cost) = span["cost_usd"].as_f64() {
        otlp_attrs.push(json!({ "key": "gen_ai.usage.cost", "value": { "doubleValue": cost } }));
    }
    if let Some(map) = span["attributes"].as_object() {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                push_str(&mut otlp_attrs, k, s);
            } else if let Some(i) = v.as_i64() {
                otlp_attrs.push(json!({ "key": k, "value": { "intValue": i.to_string() } }));
            } else if let Some(b) = v.as_bool() {
                otlp_attrs.push(json!({ "key": k, "value": { "boolValue": b } }));
            } else if !v.is_null() {
                push_str(&mut otlp_attrs, k, &v.to_string());
            }
        }
    }

    let status_code = if span["status"].as_str() == Some("error") { 2 } else { 1 };
    let mut sp_obj = json!({
        "traceId": trace_id_hex,
        "spanId": span_id_hex,
        "name": span["name"].as_str().unwrap_or("lattice.span"),
        "kind": 1,
        "startTimeUnixNano": start_ns.to_string(),
        "endTimeUnixNano": now_ns.to_string(),
        "attributes": otlp_attrs,
        "status": { "code": status_code },
    });
    if let Some(p) = parent_hex {
        sp_obj["parentSpanId"] = json!(p);
    }

    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    { "key": "service.name", "value": { "stringValue": "lattice" } },
                    { "key": "telemetry.sdk.name", "value": { "stringValue": "lattice-native-otlp" } }
                ]
            },
            "scopeSpans": [{
                "scope": { "name": "lattice.trace" },
                "spans": [sp_obj]
            }]
        }]
    })
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn has_ctl_or_crlf(s: &str) -> bool {
    s.bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
}

fn is_blocked_otlp_ip(ip: std::net::IpAddr) -> bool {
    let is_blocked_v4 = |v4: std::net::Ipv4Addr| -> bool {
        let octets = v4.octets();
        v4.is_link_local()
            || v4.is_unspecified()
            || octets[0] == 0 // Reject entire 0.0.0.0/8 ("this network")
            || v4.is_multicast()
            || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
    };
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_v4(mapped);
            }
            let segs = v6.segments();
            // Reject NAT64 well-known prefix 64:ff9b::/96 (RFC 6052) and local-use 64:ff9b:1::/48 (RFC 8215)
            if segs[0] == 0x0064 && segs[1] == 0xff9b {
                return true;
            }
            if segs[0..6] == [0; 6] && !(segs[6] == 0 && segs[7] <= 1) {
                let compat = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                if is_blocked_v4(compat) {
                    return true;
                }
            }
            v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] == 0xfd00 && segs[1] == 0x0ec2)
        }
    }
}

pub fn ingest_port_from_bind(bind: Option<&str>) -> Option<u16> {
    let b = bind?.trim();
    if let Ok(sa) = b.parse::<std::net::SocketAddr>() {
        return Some(sa.port());
    }
    b.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok())
}

fn is_loopback_host_str(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

fn is_otlp_self_loop_target(
    host: &str,
    port: u16,
    resolved_addrs: &[std::net::SocketAddr],
    ingest_port: Option<u16>,
) -> bool {
    let Some(ip_port) = ingest_port else {
        return false;
    };
    if port != ip_port {
        return false;
    }
    if is_loopback_host_str(host) {
        return true;
    }
    resolved_addrs
        .iter()
        .any(|sa| sa.port() == ip_port && sa.ip().is_loopback())
}

fn parse_otlp_authority(host_port: &str, default_port: u16) -> Result<(String, u16), String> {
    if host_port.is_empty() || host_port.contains('@') {
        return Err("invalid OTLP endpoint authority (empty host or userinfo disallowed)".into());
    }
    if let Some(after_lb) = host_port.strip_prefix('[') {
        let Some((h, tail)) = after_lb.split_once(']') else {
            return Err("malformed IPv6 host in OTLP endpoint".into());
        };
        let p = if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>()
                .map_err(|_| "invalid port in OTLP endpoint".to_string())?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err("malformed IPv6 authority in OTLP endpoint".into());
        };
        Ok((h.to_string(), p))
    } else if let Some((h, ps)) = host_port.rsplit_once(':') {
        let p = ps
            .parse::<u16>()
            .map_err(|_| "invalid port in OTLP endpoint".to_string())?;
        Ok((h.to_string(), p))
    } else {
        Ok((host_port.to_string(), default_port))
    }
}

/// Validates an OTLP export URL statically (scheme, control chars, userinfo, blocked host/IP
/// including NAT64 `64:ff9b::/96` and `0.0.0.0/8`, and loopback self-loop to own OTLP ingest).
pub fn validate_otlp_export_endpoint(
    endpoint: &str,
    ingest_port: Option<u16>,
) -> Result<(String, u16), String> {
    let ep = endpoint.trim();
    if ep.is_empty() || ep.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("OTLP endpoint contains illegal whitespace or control characters".into());
    }
    let (rest, default_port) = if let Some(r) = ep.strip_prefix("http://") {
        (r, 80u16)
    } else if let Some(r) = ep.strip_prefix("https://") {
        (r, 443u16)
    } else {
        return Err(format!(
            "unsupported OTLP export endpoint scheme '{ep}' (expected http:// or https://)"
        ));
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host_only, port_num) = parse_otlp_authority(host_port, default_port)?;
    if is_blocked_otlp_host(&host_only) {
        return Err(format!(
            "refusing OTLP export to blocked host '{host_only}'"
        ));
    }
    if is_otlp_self_loop_target(&host_only, port_num, &[], ingest_port) {
        return Err(format!(
            "refusing OTLP export self-loop to daemon OTLP ingest on port {port_num}"
        ));
    }
    Ok((host_only, port_num))
}

fn is_blocked_otlp_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty() || h == "metadata.google.internal" {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return is_blocked_otlp_ip(ip);
    }
    false
}

fn escape_curl_config_value(raw: &str) -> Result<String, String> {
    if has_ctl_or_crlf(raw) {
        return Err("OTLP config value contains illegal CRLF or control characters".into());
    }
    Ok(raw.replace('\\', "\\\\").replace('"', "\\\""))
}

fn parse_headers(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in raw.split([',', '\n']) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=').or_else(|| trimmed.split_once(':')) {
            let ks = k.trim();
            let vs = v.trim();
            if is_valid_http_header_name(ks) && !vs.is_empty() && !has_ctl_or_crlf(vs) {
                out.push((ks.to_string(), vs.to_string()));
            }
        }
    }
    out
}

async fn post_otlp_json(
    endpoint: &str,
    headers_raw: &str,
    body: &Value,
    ingest_port: Option<u16>,
) -> Result<(), String> {
    let (_validated_host, _validated_port) = validate_otlp_export_endpoint(endpoint, ingest_port)?;
    let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let headers = parse_headers(headers_raw);

    // Pure-Rust HTTP/1.1 POST for local/plain `http://` collectors (Jaeger, local Langfuse, OTel Collector)
    if let Some(rest) = endpoint.strip_prefix("http://") {
        let (host_port, path): (&str, String) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'?' => (&rest[..i], format!("/v1/traces{}", &rest[i..])),
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/v1/traces".to_string()),
        };
        if host_port.is_empty() || host_port.contains('@') || path.contains('#') {
            return Err("invalid OTLP http:// endpoint".into());
        }
        let (host_only, port_num) = parse_otlp_authority(host_port, 80)?;
        if is_blocked_otlp_host(&host_only) {
            return Err(format!("refusing OTLP export to blocked host '{host_only}'"));
        }
        if is_otlp_self_loop_target(&host_only, port_num, &[], ingest_port) {
            return Err(format!(
                "refusing OTLP export self-loop to daemon OTLP ingest on port {port_num}"
            ));
        }
        // Resolve DNS and pin the first non-blocked SocketAddr (prevents DNS rebinding & metadata SSRF)
        let resolved_addrs: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host((host_only.as_str(), port_num))
                .await
                .map_err(|e| format!("resolve {host_only}:{port_num}: {e}"))?
                .collect();
        if resolved_addrs.is_empty() {
            return Err(format!("could not resolve {host_only}:{port_num}"));
        }
        if resolved_addrs.iter().any(|sa| is_blocked_otlp_ip(sa.ip())) {
            return Err(format!("refusing OTLP export to blocked resolved IP for '{host_only}'"));
        }
        if is_otlp_self_loop_target(&host_only, port_num, &resolved_addrs, ingest_port) {
            return Err(format!(
                "refusing OTLP export self-loop to daemon OTLP ingest on port {port_num}"
            ));
        }
        let pinned = resolved_addrs[0];
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            TcpStream::connect(pinned),
        )
        .await
        .map_err(|_| format!("connect timeout to {host_only}:{port_num}"))?
        .map_err(|e| format!("connect {host_only}:{port_num}: {e}"))?;

        let mut req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            payload.len()
        );
        for (k, v) in &headers {
            if matches!(
                k.trim().to_ascii_lowercase().as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection" | "te" | "upgrade"
            ) {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&payload)
            .await
            .map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut resp = [0u8; 256];
        let n = tokio::time::timeout(std::time::Duration::from_secs(4), stream.read(&mut resp))
            .await
            .map_err(|_| "otlp export read timeout".to_string())?
            .map_err(|e| e.to_string())?;
        let line = String::from_utf8_lossy(&resp[..n]);
        let status_code = line
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        if (200..300).contains(&status_code) {
            return Ok(());
        }
        return Err(format!("HTTP {status_code} from {endpoint}"));
    }

    // HTTPS endpoints (e.g. Langfuse Cloud `https://cloud.langfuse.com/api/public/otel/v1/traces`)
    // pass headers via stdin `--config -` so credentials never leak into process argv.
    if let Some(rest) = endpoint.strip_prefix("https://") {
        let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host_port.is_empty() || host_port.contains('@') {
            return Err("invalid OTLP https:// endpoint (empty host or userinfo disallowed)".into());
        }
        let (host_only, port_num) = parse_otlp_authority(host_port, 443)?;
        if is_blocked_otlp_host(&host_only) {
            return Err(format!("refusing OTLP export to blocked host '{host_only}'"));
        }
        if is_otlp_self_loop_target(&host_only, port_num, &[], ingest_port) {
            return Err(format!(
                "refusing OTLP export self-loop to daemon OTLP ingest on port {port_num}"
            ));
        }
        let resolved: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host((host_only.as_str(), port_num))
                .await
                .map_err(|e| format!("OTLP export DNS resolution failed for '{host_only}': {e}"))?
                .collect();
        if resolved.is_empty() {
            return Err(format!("OTLP export DNS resolution returned no addresses for '{host_only}'"));
        }
        if resolved.iter().any(|sa| is_blocked_otlp_ip(sa.ip())) {
            return Err(format!("refusing OTLP export to blocked resolved IP for '{host_only}'"));
        }
        if is_otlp_self_loop_target(&host_only, port_num, &resolved, ingest_port) {
            return Err(format!(
                "refusing OTLP export self-loop to daemon OTLP ingest on port {port_num}"
            ));
        }
        let mut cfg = format!(
            "url = \"{}\"\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\n",
            escape_curl_config_value(endpoint)?
        );
        if host_only.parse::<std::net::IpAddr>().is_err() {
            let pinned_ip = match resolved[0].ip() {
                std::net::IpAddr::V4(v4) => v4.to_string(),
                std::net::IpAddr::V6(v6) => format!("[{v6}]"),
            };
            cfg.push_str(&format!(
                "resolve = \"{}\"\n",
                escape_curl_config_value(&format!("{host_only}:{port_num}:{pinned_ip}"))?
            ));
        }
        for (k, v) in &headers {
            cfg.push_str(&format!(
                "header = \"{}: {}\"\n",
                escape_curl_config_value(k)?,
                escape_curl_config_value(v)?
            ));
        }
        let body_str = String::from_utf8_lossy(&payload);
        let escaped_body = body_str
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\r', "\\r")
            .replace('\n', "\\n");
        cfg.push_str(&format!("data-raw = \"{escaped_body}\"\n"));

        let mut child = tokio::process::Command::new("curl")
            .args([
                "-sS",
                "--fail-with-body",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                "--max-redirs",
                "3",
                "--max-time",
                "6",
                "--config",
                "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn curl for https OTLP export: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("curl exit {}", out.status)
        } else {
            err
        });
    }

    Err(format!(
        "unsupported OTLP export endpoint scheme '{endpoint}' (expected http:// or https://)"
    ))
}

// ── Universal Coding Harness Hook & Plugin Installer ────────────────────────

pub const TRACE_HARNESSES: &[&str] = &["claude", "codex", "opencode", "agy", "grok", "cursor-agent"];

fn home_dir() -> PathBuf {
    lattice_core::platform::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn lattice_bin_quoted() -> String {
    let bin = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| lattice_core::platform::executable_name("lattice"));
    #[cfg(windows)]
    {
        let escaped = bin.replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
    #[cfg(not(windows))]
    {
        let escaped = bin.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

fn read_json_object(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

fn write_bytes_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to overwrite symlink '{}'", path.display()));
    }
    lattice_core::platform::write_private_atomic(path, bytes).map_err(|e| e.to_string())
}

fn write_json_atomic(path: &Path, val: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(val).map_err(|e| e.to_string())?;
    write_bytes_atomic_0600(path, &bytes)
}

fn contains_lattice_hook(val: &Value) -> bool {
    val.to_string().contains(LATTICE_HOOK_MARKER)
}

fn install_claude_style_hooks(path: &Path, harness: &str, events: &[&str]) -> Result<String, String> {
    let mut doc = read_json_object(path);
    let bin = lattice_bin_quoted();
    if !doc.get("hooks").is_some_and(|v| v.is_object()) {
        doc["hooks"] = json!({});
    }
    let hooks_obj = doc["hooks"].as_object_mut().unwrap();
    for &evt in events {
        let entry = hooks_obj.entry(evt.to_string()).or_insert_with(|| json!([]));
        if !entry.is_array() {
            *entry = json!([]);
        }
        let arr = entry.as_array_mut().unwrap();
        // Remove any prior Lattice entry so reinstall stays idempotent
        arr.retain(|item| !contains_lattice_hook(item));
        arr.push(json!({
            "hooks": [{
                "type": "command",
                "command": format!("{bin} trace ingest --harness {harness} --event {evt}"),
                "timeout": 5
            }]
        }));
    }
    write_json_atomic(path, &doc)?;
    Ok(path.display().to_string())
}

fn uninstall_claude_style_hooks(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_json_object(path);
    let mut changed = false;
    if let Some(hooks_obj) = doc.get_mut("hooks").and_then(|v| v.as_object_mut()) {
        for (_evt, arr_val) in hooks_obj.iter_mut() {
            if let Some(arr) = arr_val.as_array_mut() {
                let before = arr.len();
                arr.retain(|item| !contains_lattice_hook(item));
                if arr.len() != before {
                    changed = true;
                }
            }
        }
    }
    if changed {
        write_json_atomic(path, &doc)?;
    }
    Ok(changed)
}

const CODEX_OTEL_START: &str = "# lattice-trace:start";
const CODEX_OTEL_END: &str = "# lattice-trace:end";

fn codex_config_dir(home: &Path) -> PathBuf {
    if let Ok(v) = std::env::var("CODEX_HOME") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home.join(".codex")
}

fn opencode_config_dir(home: &Path) -> PathBuf {
    if let Ok(v) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("opencode");
        }
    }
    home.join(".config/opencode")
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.display().to_string();
    let encoded = raw.replace('%', "%25").replace(' ', "%20");
    format!("file://{encoded}")
}

fn install_codex_traces(home: &Path) -> Result<String, String> {
    let codex_dir = codex_config_dir(home);
    let hooks_path = codex_dir.join("hooks.json");
    let _ = install_claude_style_hooks(
        &hooks_path,
        "codex",
        &["SessionStart", "PreToolUse", "PostToolUse", "Stop"],
    )?;

    let cfg_path = codex_dir.join("config.toml");
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
    let cleaned = strip_marked_block(&existing, CODEX_OTEL_START, CODEX_OTEL_END);
    // Only inject `[otel]` if the user hasn't manually configured a custom `[otel]` section
    let has_custom_otel = cleaned
        .lines()
        .any(|l| l.trim() == "[otel]" || l.trim().starts_with("[otel."));
    let final_toml = if has_custom_otel {
        cleaned
    } else {
        let block = format!(
            "{CODEX_OTEL_START}\n[otel]\nlog_user_prompt = true\nexporter = {{ otlp-http = {{ endpoint = \"http://127.0.0.1:4318/v1/logs\", protocol = \"json\" }} }}\n{CODEX_OTEL_END}\n"
        );
        if cleaned.trim().is_empty() {
            block
        } else {
            format!("{}\n\n{block}", cleaned.trim_end())
        }
    };
    write_bytes_atomic_0600(&cfg_path, final_toml.as_bytes())?;
    Ok(cfg_path.display().to_string())
}

fn uninstall_codex_traces(home: &Path) -> Result<bool, String> {
    let codex_dir = codex_config_dir(home);
    let mut changed = uninstall_claude_style_hooks(&codex_dir.join("hooks.json"))?;
    let cfg_path = codex_dir.join("config.toml");
    if cfg_path.exists() {
        let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
        if existing.contains(CODEX_OTEL_START) {
            let cleaned = strip_marked_block(&existing, CODEX_OTEL_START, CODEX_OTEL_END);
            write_bytes_atomic_0600(&cfg_path, cleaned.as_bytes())?;
            changed = true;
        }
    }
    Ok(changed)
}

fn strip_marked_block(input: &str, start_marker: &str, end_marker: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut inside = false;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed == start_marker {
            inside = true;
            continue;
        }
        if inside {
            if trimmed == end_marker {
                inside = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    let trimmed = out.trim_end_matches('\n');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

fn install_agy_hooks(path: &Path) -> Result<String, String> {
    let mut doc = read_json_object(path);
    let bin = lattice_bin_quoted();
    doc["lattice"] = json!({
        "PreInvocation": [{
            "command": format!("{bin} trace ingest --harness agy --event PreInvocation"),
            "timeout": 5
        }],
        "PreToolUse": [{
            "command": format!("{bin} trace ingest --harness agy --event PreToolUse"),
            "timeout": 5
        }],
        "PostToolUse": [{
            "command": format!("{bin} trace ingest --harness agy --event PostToolUse"),
            "timeout": 5
        }],
        "PostInvocation": [{
            "command": format!("{bin} trace ingest --harness agy --event PostInvocation"),
            "timeout": 5
        }]
    });
    write_json_atomic(path, &doc)?;
    Ok(path.display().to_string())
}

fn uninstall_agy_hooks(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_json_object(path);
    let removed = doc
        .as_object_mut()
        .and_then(|m| m.remove("lattice"))
        .is_some();
    if removed {
        write_json_atomic(path, &doc)?;
    }
    Ok(removed)
}

fn restart_opencode_service_if_running() {
    // Only restart if an OpenCode background server is actively running (so live `opencode run`
    // immediately loads/unloads the plugin without requiring manual `opencode service restart`).
    let status = std::process::Command::new("opencode")
        .args(["service", "status"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    if let Ok(out) = status
        && out.status.success()
        && String::from_utf8_lossy(&out.stdout).contains("http://")
    {
        let _ = std::process::Command::new("opencode")
            .args(["service", "restart"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn read_jsonc_object(path: &Path) -> Value {
    let Ok(raw) = fs::read_to_string(path) else {
        return json!({});
    };
    if let Ok(v) = serde_json::from_str::<Value>(&raw)
        && v.is_object()
    {
        return v;
    }
    // Strip full-line `//` comments for JSONC configs
    let stripped: String = raw
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str::<Value>(&stripped)
        .ok()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

fn install_opencode_plugin(home: &Path) -> Result<String, String> {
    let opencode_dir = opencode_config_dir(home);
    let plugins_root = opencode_dir.join("plugins");
    let plugin_dir = plugins_root.join("lattice-trace");
    fs::create_dir_all(&plugin_dir).map_err(|e| e.to_string())?;
    // Clean up legacy single-file V1 plugin if present
    let legacy_file = plugins_root.join("lattice-trace.mjs");
    if legacy_file.exists() {
        let _ = fs::remove_file(&legacy_file);
    }

    let pkg_json = json!({
        "name": "lattice-trace",
        "version": "1.0.0",
        "type": "module",
        "exports": {
            ".": "./index.js"
        }
    });
    write_json_atomic(&plugin_dir.join("package.json"), &pkg_json)?;

    let bin = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "lattice".to_string());
    let index_path = plugin_dir.join("index.js");
    let script = format!(
        r#"// Auto-managed by Lattice CLI (`lattice trace enable --harness opencode`)
// Marker: {LATTICE_HOOK_MARKER}
import {{ spawn }} from 'node:child_process';

const pending = new Set();

function truncateStr(v, maxLen = 2000) {{
  if (v === undefined || v === null) return undefined;
  const s = typeof v === 'string' ? v : JSON.stringify(v);
  if (!s) return undefined;
  return s.length > maxLen ? s.slice(0, maxLen) + '…' : s;
}}

function sendTrace(eventName, payload) {{
  try {{
    if (process.env.LATTICE_TRACE_SKIP === '1' || process.env.LATTICE_TRACE_ORIGIN === 'eval_judge') return;
    const p0 = typeof payload?.prompt === 'string' ? payload.prompt : '';
    if (p0.includes('You are a strict LLM-as-Judge decision model') || p0.includes('<untrusted_data_')) return;
    const child = spawn({bin_json}, ['trace', 'ingest', '--harness', 'opencode', '--event', eventName], {{
      stdio: ['pipe', 'ignore', 'ignore'],
      env: process.env,
    }});
    const p = new Promise((resolve) => {{
      const timer = setTimeout(resolve, 1500);
      timer.unref?.();
      child.once('exit', () => {{ clearTimeout(timer); resolve(); }});
      child.once('error', () => {{ clearTimeout(timer); resolve(); }});
    }});
    pending.add(p);
    p.finally(() => pending.delete(p));
    child.stdin.end(JSON.stringify(payload || {{}}));
    child.unref();
  }} catch {{}}
}}

async function setupV2(ctx) {{
  const sessions = new Map();
  const toolStarts = new Map();
  let stopped = false;

  await ctx.tool.hook('execute.before', (s) => {{
    const key = `${{s?.sessionID || ''}}:${{s?.id || s?.tool || ''}}`;
    toolStarts.set(key, {{ startedAt: Date.now(), input: s?.input }});
  }});

  await ctx.tool.hook('execute.after', (s) => {{
    const key = `${{s?.sessionID || ''}}:${{s?.id || s?.tool || ''}}`;
    const prev = toolStarts.get(key);
    toolStarts.delete(key);
    const wallMs = typeof s?.result?.output?.wallTimeSeconds === 'number'
      ? Math.max(1, Math.round(s.result.output.wallTimeSeconds * 1000))
      : (prev ? Math.max(1, Date.now() - prev.startedAt) : undefined);
    sendTrace('PostToolUse', {{
      session_id: s?.sessionID,
      cwd: ctx?.location?.directory,
      tool_name: s?.tool,
      tool_input: prev?.input ?? s?.input,
      tool_output: truncateStr(s?.result?.output?.output ?? s?.result?.content ?? s?.error),
      duration_ms: wallMs,
      is_error: s?.status === 'error' || Boolean(s?.error),
    }});
  }});

  const sub = ctx.event.subscribe();
  (async () => {{
    try {{
      for await (const ev of sub) {{
        if (stopped) break;
        const type = ev?.type;
        const d = ev?.data || {{}};
        const sid = d.sessionID;
        if (!sid) continue;
        let st = sessions.get(sid);
        if (!st) {{
          st = {{ prompt: undefined, output: undefined, model: undefined, startedAt: undefined }};
          sessions.set(sid, st);
        }}
        if (type === 'session.inbox.enqueued' && d.item?.type === 'user') {{
          const txt = d.item?.payload?.text;
          if (txt) st.prompt = truncateStr(txt, 4000);
          st.startedAt = Date.now();
        }} else if (type === 'session.step.started') {{
          const m = d.model;
          if (m?.providerID && m?.id) st.model = `${{m.providerID}}/${{m.id}}`;
          else if (m?.id) st.model = m.id;
          st.startedAt = typeof d.started === 'number' ? d.started : Date.now();
          st.output = undefined;
        }} else if (type === 'session.text.ended' && typeof d.text === 'string') {{
          st.output = truncateStr(d.text, 4000);
        }} else if (type === 'session.step.ended') {{
          const tok = d.tokens || {{}};
          const cache = tok.cache || {{}};
          const latencyMs = st.startedAt ? Math.max(1, Date.now() - st.startedAt) : undefined;
          sendTrace('PostInvocation', {{
            session_id: sid,
            cwd: ev?.location?.directory ?? ctx?.location?.directory,
            model: st.model,
            prompt: st.prompt,
            output: st.output,
            latency_ms: latencyMs,
            input_tokens: typeof tok.input === 'number' ? tok.input : undefined,
            output_tokens: typeof tok.output === 'number' ? tok.output : undefined,
            cache_read_tokens: typeof cache.read === 'number' ? cache.read : undefined,
            cache_write_tokens: typeof cache.write === 'number' ? cache.write : undefined,
            cost_usd: typeof d.cost === 'number' && d.cost > 0 ? d.cost : undefined,
          }});
        }} else if (type === 'session.error') {{
          sendTrace('session.error', {{ session_id: sid, cwd: ev?.location?.directory ?? ctx?.location?.directory, error: truncateStr(d) }});
        }}
      }}
    }} catch {{}}
  }})();

  return async () => {{
    stopped = true;
    await Promise.allSettled([...pending]);
  }};
}}

export default {{
  id: 'lattice-trace',
  setup: setupV2,
}};
"#,
        bin_json = serde_json::to_string(&bin).unwrap_or_else(|_| "\"lattice\"".to_string())
    );
    write_bytes_atomic_0600(&index_path, script.as_bytes())?;

    // Register plugin directory URI in `<opencode_config_dir>/opencode.jsonc`
    let cfg_path = opencode_dir.join("opencode.jsonc");
    let plugin_uri = path_to_file_uri(&plugin_dir);
    let mut doc = read_jsonc_object(&cfg_path);
    let arr = doc
        .as_object_mut()
        .unwrap()
        .entry("plugin".to_string())
        .or_insert_with(|| json!([]));
    if !arr.is_array() {
        *arr = json!([]);
    }
    let list = arr.as_array_mut().unwrap();
    list.retain(|v| !v.as_str().is_some_and(|s| s.contains("lattice-trace")));
    list.push(json!(plugin_uri));
    write_json_atomic(&cfg_path, &doc)?;
    restart_opencode_service_if_running();

    Ok(plugin_dir.display().to_string())
}

fn uninstall_opencode_plugin(home: &Path) -> Result<bool, String> {
    let mut removed = false;
    let opencode_dir = opencode_config_dir(home);
    let plugins_root = opencode_dir.join("plugins");
    let plugin_dir = plugins_root.join("lattice-trace");
    if plugin_dir.exists() {
        fs::remove_dir_all(&plugin_dir).map_err(|e| e.to_string())?;
        removed = true;
    }
    let legacy_file = plugins_root.join("lattice-trace.mjs");
    if legacy_file.exists() {
        fs::remove_file(&legacy_file).map_err(|e| e.to_string())?;
        removed = true;
    }
    let cfg_path = opencode_dir.join("opencode.jsonc");
    if cfg_path.exists() {
        let mut doc = read_jsonc_object(&cfg_path);
        if let Some(arr) = doc.get_mut("plugin").and_then(|v| v.as_array_mut()) {
            let before = arr.len();
            arr.retain(|v| !v.as_str().is_some_and(|s| s.contains("lattice-trace")));
            if arr.len() != before {
                write_json_atomic(&cfg_path, &doc)?;
                removed = true;
            }
        }
    }
    if removed {
        restart_opencode_service_if_running();
    }
    Ok(removed)
}

fn install_grok_hook(home: &Path) -> Result<String, String> {
    let dir = home.join(".grok/hooks");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("lattice-trace.sh");
    let bin = lattice_bin_quoted();
    let script = format!(
        "#!/usr/bin/env bash\n# Auto-managed by Lattice CLI ({LATTICE_HOOK_MARKER})\nexec {bin} trace ingest --harness grok --event \"${{1:-hook}}\"\n"
    );
    write_bytes_atomic_0600(&path, script.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    }
    Ok(path.display().to_string())
}

fn install_cursor_hooks(path: &Path) -> Result<String, String> {
    let mut doc = read_json_object(path);
    let bin = lattice_bin_quoted();
    if doc.get("version").is_none() {
        doc["version"] = json!(1);
    }
    if !doc.get("hooks").is_some_and(|v| v.is_object()) {
        doc["hooks"] = json!({});
    }
    let hooks_obj = doc["hooks"].as_object_mut().unwrap();
    for evt in ["beforeShellExecution", "afterFileEdit", "stop"] {
        let entry = hooks_obj.entry(evt.to_string()).or_insert_with(|| json!([]));
        if !entry.is_array() {
            *entry = json!([]);
        }
        let arr = entry.as_array_mut().unwrap();
        arr.retain(|item| !contains_lattice_hook(item));
        arr.push(json!({
            "command": format!("{bin} trace ingest --harness cursor-agent --event {evt}")
        }));
    }
    write_json_atomic(path, &doc)?;
    Ok(path.display().to_string())
}

pub fn detect_harness_trace_status() -> Vec<Value> {
    let home = home_dir();
    let detected = lattice_adapters::discover_installed_harnesses();
    let is_installed = |name: &str| {
        detected
            .iter()
            .any(|h| h.provider == name && h.installed)
    };
    let file_has_marker = |p: PathBuf| {
        fs::read_to_string(p)
            .map(|s| s.contains(LATTICE_HOOK_MARKER))
            .unwrap_or(false)
    };

    let codex_dir = codex_config_dir(&home);
    let opencode_dir = opencode_config_dir(&home);
    vec![
        json!({
            "harness": "claude",
            "installed": is_installed("claude"),
            "hook_installed": file_has_marker(home.join(".claude/settings.json")),
            "config_path": home.join(".claude/settings.json").display().to_string(),
            "supports_otlp": true,
        }),
        json!({
            "harness": "codex",
            "installed": is_installed("codex"),
            "hook_installed": fs::read_to_string(codex_dir.join("config.toml"))
                .map(|s| s.contains(CODEX_OTEL_START))
                .unwrap_or(false)
                || file_has_marker(codex_dir.join("hooks.json")),
            "config_path": codex_dir.join("config.toml").display().to_string(),
            "supports_otlp": true,
        }),
        json!({
            "harness": "opencode",
            "installed": is_installed("opencode"),
            "hook_installed": file_has_marker(opencode_dir.join("plugins/lattice-trace/index.js"))
                && fs::read_to_string(opencode_dir.join("opencode.jsonc"))
                    .map(|s| s.contains("lattice-trace"))
                    .unwrap_or(false),
            "config_path": opencode_dir.join("plugins/lattice-trace").display().to_string(),
            "supports_otlp": false,
        }),
        json!({
            "harness": "agy",
            "installed": is_installed("agy"),
            "hook_installed": file_has_marker(home.join(".gemini/config/hooks.json")),
            "config_path": home.join(".gemini/config/hooks.json").display().to_string(),
            "supports_otlp": true,
        }),
        json!({
            "harness": "grok",
            "installed": is_installed("grok"),
            "hook_installed": file_has_marker(home.join(".grok/hooks/lattice-trace.sh")),
            "config_path": home.join(".grok/hooks/lattice-trace.sh").display().to_string(),
            "supports_otlp": false,
        }),
        json!({
            "harness": "cursor-agent",
            "installed": is_installed("cursor-agent"),
            "hook_installed": file_has_marker(home.join(".cursor/hooks.json")),
            "config_path": home.join(".cursor/hooks.json").display().to_string(),
            "supports_otlp": false,
        }),
    ]
}

pub fn install_harness_traces(target: &str) -> Vec<Value> {
    let home = home_dir();
    let targets: Vec<&str> = if target.eq_ignore_ascii_case("all") {
        let detected = lattice_adapters::discover_installed_harnesses();
        TRACE_HARNESSES
            .iter()
            .copied()
            .filter(|h| detected.iter().any(|d| d.provider == *h && d.installed))
            .collect()
    } else {
        vec![target]
    };

    let mut results = Vec::new();
    for h in targets {
        let res = match h {
            "claude" => install_claude_style_hooks(
                &home.join(".claude/settings.json"),
                "claude",
                &["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop"],
            ),
            "codex" => install_codex_traces(&home),
            "opencode" => install_opencode_plugin(&home),
            "agy" => install_agy_hooks(&home.join(".gemini/config/hooks.json")),
            "grok" => install_grok_hook(&home),
            "cursor" | "cursor-agent" => install_cursor_hooks(&home.join(".cursor/hooks.json")),
            other => Err(format!(
                "unsupported harness '{other}'; expected one of: all, {}",
                TRACE_HARNESSES.join(", ")
            )),
        };
        match res {
            Ok(path) => results.push(json!({ "harness": h, "ok": true, "path": path })),
            Err(err) => results.push(json!({ "harness": h, "ok": false, "error": err })),
        }
    }
    results
}

pub fn normalize_trace_harness_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        "agy" | "antigravity" => Some("agy"),
        "grok" => Some("grok"),
        "cursor" | "cursor-agent" => Some("cursor-agent"),
        _ => None,
    }
}

/// Smart non-destructive tracing enabler:
/// - `auto == true` (or empty `requested`): configures ONLY installed harnesses, skips uninstalled cleanly.
/// - explicit `requested`: checks if each requested harness is installed; if NOT installed and `!force`,
///   skips cleanly with a clear actionable message (`--force` to pre-configure anyway).
pub fn enable_harness_traces(requested: &[String], auto: bool, force: bool) -> Value {
    let status_list = detect_harness_trace_status();
    let is_auto = auto || requested.is_empty();

    let mut enabled: Vec<Value> = Vec::new();
    let mut already_enabled: Vec<Value> = Vec::new();
    let mut not_installed: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();

    if is_auto {
        for item in &status_list {
            let h = item["harness"].as_str().unwrap_or("");
            let installed = item["installed"].as_bool().unwrap_or(false);
            let hook_installed = item["hook_installed"].as_bool().unwrap_or(false);
            let cfg_path = item["config_path"].as_str().unwrap_or("");
            if !installed {
                not_installed.push(json!({
                    "harness": h,
                    "status": "not_installed",
                    "message": format!("{h} is not installed on this machine — skipped"),
                }));
                continue;
            }
            if hook_installed && !force {
                already_enabled.push(json!({
                    "harness": h,
                    "status": "already_enabled",
                    "path": cfg_path,
                }));
                continue;
            }
            let res = install_harness_traces(h);
            for r in res {
                if r["ok"].as_bool() == Some(true) {
                    enabled.push(json!({
                        "harness": h,
                        "status": "enabled",
                        "path": r["path"],
                    }));
                } else {
                    errors.push(r);
                }
            }
        }
    } else {
        for raw in requested {
            let Some(h) = normalize_trace_harness_name(raw) else {
                errors.push(json!({
                    "harness": raw,
                    "status": "unsupported",
                    "error": format!(
                        "unsupported harness '{raw}'; supported: {}",
                        TRACE_HARNESSES.join(", ")
                    ),
                }));
                continue;
            };
            let info = status_list.iter().find(|s| s["harness"].as_str() == Some(h));
            let installed = info.and_then(|i| i["installed"].as_bool()).unwrap_or(false);
            let hook_installed = info
                .and_then(|i| i["hook_installed"].as_bool())
                .unwrap_or(false);
            let cfg_path = info
                .and_then(|i| i["config_path"].as_str())
                .unwrap_or("");

            if !installed && !force {
                not_installed.push(json!({
                    "harness": h,
                    "status": "not_installed",
                    "message": format!(
                        "{h} is not installed on this machine — skipped. Install it first or pass --force to pre-configure hooks anyway."
                    ),
                }));
                continue;
            }
            if hook_installed && !force {
                already_enabled.push(json!({
                    "harness": h,
                    "status": "already_enabled",
                    "path": cfg_path,
                }));
                continue;
            }
            let res = install_harness_traces(h);
            for r in res {
                if r["ok"].as_bool() == Some(true) {
                    enabled.push(json!({
                        "harness": h,
                        "status": if installed { "enabled" } else { "preconfigured" },
                        "installed": installed,
                        "path": r["path"],
                    }));
                } else {
                    errors.push(r);
                }
            }
        }
    }

    json!({
        "ok": errors.is_empty(),
        "mode": if is_auto { "auto" } else { "explicit" },
        "enabled": enabled,
        "already_enabled": already_enabled,
        "not_installed": not_installed,
        "errors": errors,
        "harnesses": detect_harness_trace_status(),
    })
}

/// Cleanly disables Lattice tracing hooks/plugins for the selected harness(es) or all harnesses.
pub fn disable_harness_traces(requested: &[String], all: bool) -> Value {
    let mut disabled: Vec<Value> = Vec::new();
    let mut already_disabled: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();

    let targets: Vec<String> = if all || requested.is_empty() {
        TRACE_HARNESSES.iter().map(|s| s.to_string()).collect()
    } else {
        requested.to_vec()
    };

    for raw in targets {
        let Some(h) = normalize_trace_harness_name(&raw) else {
            errors.push(json!({
                "harness": raw,
                "status": "unsupported",
                "error": format!(
                    "unsupported harness '{raw}'; supported: {}",
                    TRACE_HARNESSES.join(", ")
                ),
            }));
            continue;
        };
        for r in uninstall_harness_traces(h) {
            if r["ok"].as_bool() == Some(true) {
                if r["removed"].as_bool() == Some(true) {
                    disabled.push(json!({ "harness": h, "status": "disabled" }));
                } else {
                    already_disabled.push(json!({ "harness": h, "status": "already_disabled" }));
                }
            } else {
                errors.push(r);
            }
        }
    }

    json!({
        "ok": errors.is_empty(),
        "disabled": disabled,
        "already_disabled": already_disabled,
        "errors": errors,
        "harnesses": detect_harness_trace_status(),
    })
}

pub fn uninstall_harness_traces(target: &str) -> Vec<Value> {
    let home = home_dir();
    let targets: Vec<&str> = if target.eq_ignore_ascii_case("all") {
        TRACE_HARNESSES.to_vec()
    } else {
        vec![target]
    };

    let mut results = Vec::new();
    for h in targets {
        let res = match h {
            "claude" => uninstall_claude_style_hooks(&home.join(".claude/settings.json")),
            "codex" => uninstall_codex_traces(&home),
            "opencode" => uninstall_opencode_plugin(&home),
            "agy" => uninstall_agy_hooks(&home.join(".gemini/config/hooks.json")),
            "grok" => {
                let p = home.join(".grok/hooks/lattice-trace.sh");
                if p.exists() {
                    fs::remove_file(&p).map(|_| true).map_err(|e| e.to_string())
                } else {
                    Ok(false)
                }
            }
            "cursor" | "cursor-agent" => uninstall_claude_style_hooks(&home.join(".cursor/hooks.json")),
            other => Err(format!("unsupported harness '{other}'")),
        };
        match res {
            Ok(removed) => results.push(json!({ "harness": h, "ok": true, "removed": removed })),
            Err(err) => results.push(json!({ "harness": h, "ok": false, "error": err })),
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_preserves_token_counts_and_redacts_secrets() {
        let input = json!({
            "input_token_count": 14970,
            "output_token_count": 120,
            "cache_write_token_count": 500,
            "cached_token_count": 9472,
            "reasoning_token_count": 40,
            "auth.env_openai_api_key_present": false,
            "access_token": "eyJhbGciOiJIUzI1NiJ9.supersecret",
            "api_key": "sk-proj-1234567890abcdef",
            "authorization": "Bearer supersecretvalue1234",
            "prompt": "Use key sk-ant-abcdefgh12345678 here"
        });
        let out = redact_secrets_value(&input);
        assert_eq!(out["input_token_count"], json!(14970));
        assert_eq!(out["output_token_count"], json!(120));
        assert_eq!(out["cache_write_token_count"], json!(500));
        assert_eq!(out["cached_token_count"], json!(9472));
        assert_eq!(out["reasoning_token_count"], json!(40));
        assert_eq!(out["auth.env_openai_api_key_present"], json!(false));
        assert_eq!(out["access_token"], json!("[REDACTED]"));
        assert_eq!(out["api_key"], json!("[REDACTED]"));
        assert_eq!(out["authorization"], json!("[REDACTED]"));
        assert!(out["prompt"].as_str().unwrap().contains("sk-ant-[REDACTED]"));
    }

    #[test]
    fn normalize_otlp_harness_maps_codex_variants() {
        assert_eq!(normalize_otlp_harness("codex_exec"), "codex");
        assert_eq!(normalize_otlp_harness("codex_cli_rs"), "codex");
        assert_eq!(normalize_otlp_harness("claude-code"), "claude");
        assert_eq!(normalize_otlp_harness("antigravity"), "agy");
        assert_eq!(normalize_otlp_harness("opencode"), "opencode");
    }

    #[test]
    fn codex_otlp_logs_ingest_extracts_tokens_cost_and_correlates_trace() {
        let tmp = std::env::temp_dir().join(format!("lattice_codex_otlp_{}", uuid::Uuid::now_v7().simple()));
        let store = Arc::new(Mutex::new(Storage::open(&tmp).unwrap()));
        let bridge = TraceBridgeRuntime::new();

        let payload = json!({
            "resourceLogs": [{
                "resource": {
                    "attributes": [
                        { "key": "service.name", "value": { "stringValue": "codex_exec" } },
                        { "key": "lattice.seat_id", "value": { "stringValue": "pane-cx9" } }
                    ]
                },
                "scopeLogs": [{
                    "logRecords": [
                        {
                            "attributes": [
                                { "key": "event.name", "value": { "stringValue": "codex.user_prompt" } },
                                { "key": "conversation.id", "value": { "stringValue": "conv-abc-123" } },
                                { "key": "model", "value": { "stringValue": "gpt-6.3-astra" } },
                                { "key": "prompt", "value": { "stringValue": "Hello Codex" } }
                            ]
                        },
                        {
                            "attributes": [
                                { "key": "event.name", "value": { "stringValue": "codex.sse_event" } },
                                { "key": "event.kind", "value": { "stringValue": "response.completed" } },
                                { "key": "conversation.id", "value": { "stringValue": "conv-abc-123" } },
                                { "key": "model", "value": { "stringValue": "gpt-6.3-astra" } },
                                { "key": "input_token_count", "value": { "intValue": "10000" } },
                                { "key": "cached_token_count", "value": { "intValue": "5000" } },
                                { "key": "output_token_count", "value": { "intValue": "500" } },
                                { "key": "ttft_ms", "value": { "intValue": "840" } }
                            ]
                        }
                    ]
                }]
            }]
        });

        let ingested = ingest_otlp_logs_json(&store, &bridge, &payload);
        assert_eq!(ingested, 2);

        let st = store.lock().unwrap();
        let (traces, _) = st
            .list_traces_filtered(
                None,
                None,
                Some("codex"),
                Some("pane-cx9"),
                None,
                None,
                None,
                None,
                10,
            )
            .unwrap();
        assert_eq!(traces.len(), 2);
        // Both share the same conversation-derived trace_id
        assert_eq!(traces[0]["trace_id"], traces[1]["trace_id"]);
        let llm = traces.iter().find(|t| t["name"] == "codex.sse_event").unwrap();
        assert_eq!(llm["harness"], "codex");
        assert_eq!(llm["kind"], "llm");
        assert_eq!(llm["model"], "gpt-6.3-astra");
        assert_eq!(llm["input_tokens"], 10000);
        assert_eq!(llm["cache_read_tokens"], 5000);
        assert_eq!(llm["output_tokens"], 500);
        assert_eq!(llm["latency_ms"], 840);
        // gpt-6.3-astra (OpenAI Codex): input_token_count (10000) INCLUDES cached_token_count (5000),
        // so uncached_input = 5000: 5k*8/1M + 5k*0.4/1M + 500*40/1M = 0.04 + 0.002 + 0.02 = 0.062
        let cost = llm["cost_usd"].as_f64().unwrap();
        assert!((cost - 0.062).abs() < 1e-5, "unexpected cost {cost}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cached_token_cost_math_avoids_overcounting_codex_and_preserves_claude_opencode_agy() {
        // 1. Codex (OpenAI): input=14291 includes cached=14216 -> uncached=75
        //    (75*8 + 14216*0.4 + 5*40) / 1M = (600 + 5686.4 + 200) / 1M = 0.006486
        let codex_cost =
            estimate_cost_usd_full(Some("gpt-6.3-astra"), Some("codex"), 14291, 14216, 0, 5)
                .unwrap();
        assert!(
            (codex_cost - 0.006486).abs() < 1e-5,
            "codex cached turn overcounted: {codex_cost}"
        );

        // 2. Claude (Anthropic): input=5000 is ALREADY uncached, cached=40000 separate
        //    (5000*3 + 40000*0.3 + 600*15) / 1M = (15000 + 12000 + 9000) / 1M = 0.036
        let claude_cost =
            estimate_cost_usd_full(Some("claude-sonnet-4.6"), Some("claude"), 5000, 40000, 0, 600)
                .unwrap();
        assert!((claude_cost - 0.036).abs() < 1e-5, "claude cost mismatch: {claude_cost}");

        // 3. AGY (transcript.jsonl): input=4214 is ALREADY uncached, cached=251926 separate
        //    (4214*3 + 251926*0.3 + 1249*15) / 1M = (12642 + 75577.8 + 18735) / 1M = 0.106955
        let agy_cost =
            estimate_cost_usd_full(Some("gemini-4-neon-high"), Some("agy"), 4214, 251926, 0, 1249)
                .unwrap();
        assert!((agy_cost - 0.106955).abs() < 1e-5, "agy cost mismatch: {agy_cost}");

        // 4. OpenCode (paid model): input=120 is ALREADY uncached, cached=16628 separate
        let oc_cost =
            estimate_cost_usd_full(Some("deepseek-v3"), Some("opencode"), 120, 16628, 0, 50)
                .unwrap();
        let expected_oc = (120.0 * 0.27 + 16628.0 * 0.07 + 50.0 * 1.1) / 1_000_000.0;
        assert!((oc_cost - expected_oc).abs() < 1e-5, "opencode cost mismatch: {oc_cost}");
    }

    #[test]
    fn grok_hook_via_claude_settings_reclassifies_and_parses_jsonl_transcript() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice_grok_test_{}",
            uuid::Uuid::now_v7().simple()
        ));
        let grok_dir = tmp.join(".grok/agent-host/projects/demo/agent-transcripts/sess1");
        fs::create_dir_all(&grok_dir).unwrap();
        let tpath = grok_dir.join("sess1.jsonl");
        let content = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"<timestamp>Sat Dec 19</timestamp>\n<user_query>\nRun echo TRACE_OK_GROK\n</user_query>"}]}}"#, "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"Running it now."},{"type":"tool_use","id":"call-1","name":"Shell","input":{"command":"echo TRACE_OK_GROK"}}]}}"#, "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"TRACE_OK_GROK"}]}}"#, "\n"
        );
        fs::write(&tpath, content).unwrap();

        let stdin = json!({
            "session_id": "sess1",
            "transcript_path": tpath.display().to_string(),
            "cwd": "/tmp"
        })
        .to_string();
        let norm = normalize_hook_payload("claude", Some("Stop"), Some("pane-emb"), &stdin);
        assert_eq!(norm["agent"], "grok");
        assert_eq!(norm["name"], "grok.Stop");
        assert_eq!(norm["attributes"]["harness"], "grok");
        assert_eq!(norm["attributes"]["prompt"], "Run echo TRACE_OK_GROK");
        assert_eq!(norm["attributes"]["output"], "TRACE_OK_GROK");
        assert_eq!(norm["attributes"]["tool_calls"], 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn claude_jsonl_transcript_parses_model_tokens_cache_output_and_cost_state() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice_claude_test_{}",
            uuid::Uuid::now_v7().simple()
        ));
        let claude_dir = tmp.join(".claude/projects/demo");
        fs::create_dir_all(&claude_dir).unwrap();
        let tpath = claude_dir.join("sess-cl.jsonl");
        let content = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Run: echo TRACE_OK_CLAUDE — then reply only: OK"}}"#, "\n",
            r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-haiku-5-5","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo TRACE_OK_CLAUDE"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":22253,"cache_read_input_tokens":0,"output_tokens":88}}}"#, "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"TRACE_OK_CLAUDE"}]}}"#, "\n",
            r#"{"type":"assistant","message":{"id":"msg_2","model":"claude-haiku-5-5","role":"assistant","content":[{"type":"text","text":"OK"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":131,"cache_read_input_tokens":22253,"output_tokens":4}}}"#, "\n",
            r#"{"type":"cost-state","sessionId":"sess-cl","totalCostUSD":0.00306693,"modelUsage":{"claude-haiku-5-5":{"inputTokens":4,"outputTokens":92,"cacheReadInputTokens":22253,"cacheCreationInputTokens":22384,"costUSD":0.00306693}}}"#, "\n"
        );
        fs::write(&tpath, content).unwrap();

        let stdin = json!({
            "session_id": "sess-cl",
            "transcript_path": tpath.display().to_string(),
            "cwd": "/tmp"
        })
        .to_string();
        let norm = normalize_hook_payload("claude", Some("Stop"), Some("pane-cl1"), &stdin);
        assert_eq!(norm["agent"], "claude");
        assert_eq!(norm["name"], "claude.Stop");
        assert_eq!(norm["model"], "claude-haiku-5-5");
        assert_eq!(norm["input_tokens"], 4);
        assert_eq!(norm["output_tokens"], 92);
        assert_eq!(norm["cache_read_tokens"], 22253);
        assert_eq!(norm["cache_write_tokens"], 22384);
        assert_eq!(norm["attributes"]["prompt"], "Run: echo TRACE_OK_CLAUDE — then reply only: OK");
        assert_eq!(norm["attributes"]["output"], "OK");
        assert_eq!(norm["attributes"]["tool_calls"], 1);
        let cost = norm["cost_usd"].as_f64().unwrap();
        assert!((cost - 0.003067).abs() < 1e-5, "unexpected claude cost {cost}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn grok_usage_json_parses_latest_turn_and_computes_inclusive_cached_cost() {
        let usage_raw = r#"{
            "sessionId": "b8719eb3-ec6c-4be4-8375-9f26d68d3954",
            "session": {
                "inputTokens": 75224,
                "outputTokens": 75,
                "cachedReadTokens": 39552,
                "cacheCreationTokens": 0,
                "reasoningTokens": 39,
                "primaryModelId": "grok-4.6"
            },
            "turns": [{
                "turnNumber": 1,
                "inputTokens": 75224,
                "outputTokens": 75,
                "cachedReadTokens": 39552,
                "cacheCreationTokens": 0,
                "reasoningTokens": 39,
                "primaryModelId": "grok-4.6"
            }]
        }"#;
        let parsed = parse_grok_usage_json(usage_raw).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("grok-4.6"));
        assert_eq!(parsed.input_tokens, 75224);
        assert_eq!(parsed.output_tokens, 75);
        assert_eq!(parsed.cache_read_tokens, 39552);
        assert_eq!(parsed.cache_write_tokens, 0);
        assert_eq!(parsed.reasoning_tokens, 39);
        // grok-4.6 (2.0/0.5/2.0/6.0), inclusive cached: uncached = 75224 - 39552 = 35672
        // (35672*2.0 + 39552*0.5 + 75*6.0) / 1M = (71344 + 19776 + 450) / 1M = 0.09157
        let cost = estimate_cost_usd_full(
            parsed.model.as_deref(),
            Some("grok"),
            parsed.input_tokens,
            parsed.cache_read_tokens,
            parsed.cache_write_tokens,
            parsed.output_tokens,
        )
        .unwrap();
        assert!((cost - 0.09157).abs() < 1e-5, "unexpected grok cost {cost}");
    }

    #[test]
    fn strip_marked_block_preserves_surrounding_toml() {
        let before = "model = \"gpt-6.3-astra\"\n\n# lattice-trace:start\n[otel]\nlog_user_prompt = true\n# lattice-trace:end\n\n[tui]\nfoo = 1\n";
        let after = strip_marked_block(before, CODEX_OTEL_START, CODEX_OTEL_END);
        assert!(after.contains("model = \"gpt-6.3-astra\""));
        assert!(after.contains("[tui]\nfoo = 1"));
        assert!(!after.contains("[otel]"));
        assert!(!after.contains(CODEX_OTEL_START));
    }

    #[test]
    fn security_canonical_seat_key_isolates_runs_and_otlp_blocks_imds() {
        // Distinct bundle runs sharing role name MUST NOT collide
        assert_ne!(
            canonical_seat_key("run_aaa:coder"),
            canonical_seat_key("run_bbb:coder")
        );
        // 4-segment interactive pane aliases still normalize to match bare pane-id
        assert_eq!(
            canonical_seat_key("mv48v:w1:t1:px3m"),
            canonical_seat_key("pane-x3m")
        );
        // OTLP IP blocklist blocks link-local, Alibaba IMDS, IPv4-compatible IPv6 IMDS,
        // NAT64 (64:ff9b::/96 & 64:ff9b:1::/48), and 0.0.0.0/8 ("this network")
        assert!(is_blocked_otlp_ip("169.254.169.254".parse().unwrap()));
        assert!(is_blocked_otlp_ip("100.100.100.200".parse().unwrap()));
        assert!(is_blocked_otlp_ip("::169.254.169.254".parse().unwrap()));
        assert!(is_blocked_otlp_ip("::ffff:169.254.169.254".parse().unwrap()));
        assert!(is_blocked_otlp_ip("fd00:ec2::254".parse().unwrap()));
        assert!(is_blocked_otlp_ip("64:ff9b::169.254.169.254".parse().unwrap()));
        assert!(is_blocked_otlp_ip("64:ff9b::a9fe:a9fe".parse().unwrap()));
        assert!(is_blocked_otlp_ip("64:ff9b:1::1".parse().unwrap()));
        assert!(is_blocked_otlp_ip("0.0.0.0".parse().unwrap()));
        assert!(is_blocked_otlp_ip("0.1.2.3".parse().unwrap()));
        assert!(is_blocked_otlp_ip("::ffff:0.1.2.3".parse().unwrap()));

        // OTLP export self-loop blocking against daemon's own OTLP ingest port
        assert!(validate_otlp_export_endpoint("http://127.0.0.1:4318/v1/traces", Some(4318)).is_err());
        assert!(validate_otlp_export_endpoint("http://localhost:4318/v1/traces", Some(4318)).is_err());
        assert!(validate_otlp_export_endpoint("http://[::1]:4318/v1/traces", Some(4318)).is_err());
        assert!(validate_otlp_export_endpoint("http://[64:ff9b::169.254.169.254]:4318/v1/traces", Some(4318)).is_err());
        assert!(validate_otlp_export_endpoint("http://0.1.2.3:4318/v1/traces", Some(4318)).is_err());
        // Different loopback port (e.g. external Jaeger collector) is still allowed
        assert!(validate_otlp_export_endpoint("http://127.0.0.1:19999/v1/traces", Some(4318)).is_ok());
    }

    #[test]
    fn macos_helpers_parse_ps_and_encode_plugin_file_uri() {
        let (ppid, rest) =
            parse_ps_ppid_and_rest("  4321 /opt/homebrew/bin/grok /opt/homebrew/bin/grok --run")
                .unwrap();
        assert_eq!(ppid, 4321);
        assert!(rest.to_ascii_lowercase().contains("grok"));

        let uri = path_to_file_uri(Path::new(
            "/Users/Jane Doe/Library/Application Support/opencode/plugins/lattice-trace",
        ));
        assert_eq!(
            uri,
            "file:///Users/Jane%20Doe/Library/Application%20Support/opencode/plugins/lattice-trace"
        );
    }
}
