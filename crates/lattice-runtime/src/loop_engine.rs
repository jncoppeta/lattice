//! Daemon-native automation loop supervisor, pure-Rust cron evaluator, token-bucket
//! rate limiter, queue consumers with automatic lease heartbeating, polling file
//! watchers with canonical path jail, headless idle-gated agent watches, durable
//! inter-agent message delivery pump, federation outbox drainer, and periodic
//! automation store maintenance.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lattice_adapters::{AdapterInvocation, AdapterOutcome, run_adapter_turn};
use lattice_core::domain::resolve_harness_profile;
use lattice_core::sha256_hex;
use lattice_core::utc::UtcDateTime;
use lattice_pty::PtyManager;
use lattice_storage::{
    AgentMessageEnqueueInput, LoopActionConfig, NativeLoopConfig, NativeLoopRunLog,
    QueuedAgentMessage, Storage, WorkQueueJob, WorkQueuePushInput,
};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::api_adapter::{
    AdapterInvokeRequest, RemoteEnqueueIntent, invoke_api_adapter,
};
use crate::engine::ExecutionEngine;
use crate::eval_evaluators::redact_eval_text;
use crate::eval_mesh::FederationClient;
use crate::pipeline_transform::{
    apply_transform, eval_filter, evaluate_routes, parse_machine_queue_ref, render_string_template,
};

const MAX_WATCH_FILES: usize = 10_000;
const MAX_WATCH_HASH_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
const MAX_QUEUE_LOOP_DEPTH: u32 = 8;
const MAX_SELF_LOOP_REENTRIES: usize = 3;
const MAX_LOOP_ACTION_FANOUT: usize = 16;
const MSG_DELIVERY_BATCH_LIMIT: usize = 100;
const DEFAULT_QUEUE_LEASE_MS: u64 = 30_000;
const MIN_ADAPTER_POLL_INTERVAL_MS: u64 = 5_000;
const DEFAULT_ADAPTER_POLL_INTERVAL_MS: u64 = 60_000;
const DEFAULT_FILE_WATCH_INTERVAL_MS: u64 = 2_000;
const DEFAULT_AGENT_WATCH_INTERVAL_MS: u64 = 60_000;
const DEFAULT_IDLE_GRACE_MS: u64 = 3_000;
const DEFAULT_MSG_IDLE_GRACE_MS: u64 = 600;
const DEFAULT_HEADLESS_AGENT_TIMEOUT_MS: u64 = 300_000;
const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
const MSG_PUMP_INTERVAL: Duration = Duration::from_secs(1);
const OUTBOX_DRAIN_INTERVAL: Duration = Duration::from_secs(5);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

fn redact_log_text(raw: &str, max_chars: usize) -> String {
    let redacted = redact_eval_text(raw);
    redacted.chars().take(max_chars).collect()
}

// ── 1. Pure-Rust 5-Field Cron Evaluator (Howard Hinnant UTC Civil Calendar) ───

/// Howard Hinnant's public-domain civil-from-days algorithm (UTC).
/// Converts days since 1970-01-01 to `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

/// Pure-Rust 5-field UTC cron schedule evaluator (`min hour dom month dow`).
/// Supports `*`, `*/n`, single integers, comma lists, ranges `a-b`, stepped ranges `a-b/n`,
/// `dow` Sunday as `0` or `7`, and common aliases (`@hourly`, `@daily`, `@midnight`, `@weekly`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCron {
    minutes: [bool; 60],
    hours: [bool; 24],
    doms: [bool; 32],   // 1..=31
    months: [bool; 13], // 1..=12
    dows: [bool; 7],    // 0..=6 (0 = Sunday)
}

impl ParsedCron {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let normalized = match expr.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            other => other,
        };
        let parts: Vec<&str> = normalized.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!(
                "invalid cron expression '{expr}': expected 5 fields (min hour dom month dow)"
            ));
        }

        let mut minutes = [false; 60];
        let mut hours = [false; 24];
        let mut doms = [false; 32];
        let mut months = [false; 13];
        let mut dows = [false; 7];

        parse_cron_field(parts[0], 0, 59, &mut minutes)?;
        parse_cron_field(parts[1], 0, 23, &mut hours)?;
        parse_cron_field(parts[2], 1, 31, &mut doms)?;
        parse_cron_field(parts[3], 1, 12, &mut months)?;
        let mut raw_dows = [false; 8];
        parse_cron_field(parts[4], 0, 7, &mut raw_dows)?;
        dows.copy_from_slice(&raw_dows[..7]);
        if raw_dows[7] {
            dows[0] = true;
        }

        Ok(Self {
            minutes,
            hours,
            doms,
            months,
            dows,
        })
    }

    /// Evaluates whether the UTC minute represented by `epoch_secs` matches this cron schedule.
    pub fn matches_epoch_secs(&self, epoch_secs: i64) -> bool {
        let days = epoch_secs.div_euclid(86_400);
        let tod = epoch_secs.rem_euclid(86_400) as u32;
        let hour = (tod / 3600) as usize;
        let minute = ((tod % 3600) / 60) as usize;
        let dow = (days + 4).rem_euclid(7) as usize; // 1970-01-01 was Thursday (4)
        let (_year, month, day) = civil_from_days(days);
        self.minutes.get(minute).copied().unwrap_or(false)
            && self.hours.get(hour).copied().unwrap_or(false)
            && self.doms.get(day as usize).copied().unwrap_or(false)
            && self.months.get(month as usize).copied().unwrap_or(false)
            && self.dows.get(dow).copied().unwrap_or(false)
    }

    /// Checks whether this cron expression should fire for `epoch_secs`, deduplicating
    /// per UTC minute via `last_fired_minute`. Updates `last_fired_minute` when returning `true`.
    pub fn should_fire_epoch_secs(
        &self,
        epoch_secs: i64,
        last_fired_minute: &mut Option<i64>,
    ) -> bool {
        let minute_bucket = epoch_secs.div_euclid(60);
        if *last_fired_minute == Some(minute_bucket) {
            return false;
        }
        if self.matches_epoch_secs(epoch_secs) {
            *last_fired_minute = Some(minute_bucket);
            true
        } else {
            false
        }
    }
}

fn parse_cron_field(field: &str, min: usize, max: usize, out: &mut [bool]) -> Result<(), String> {
    if field.trim().is_empty() {
        return Err("empty cron field".into());
    }
    let mut matched_any = false;
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty list item in cron field '{field}'"));
        }
        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let s: usize = rhs
                .parse()
                .map_err(|_| format!("invalid cron step '{rhs}'"))?;
            if s == 0 {
                return Err("cron step cannot be 0".into());
            }
            if s > max.max(1) {
                return Err(format!("cron step '{s}' exceeds field maximum {max}"));
            }
            (lhs, s)
        } else {
            (part, 1usize)
        };

        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let sa: usize = a
                .parse()
                .map_err(|_| format!("invalid cron range start '{a}'"))?;
            let sb: usize = b
                .parse()
                .map_err(|_| format!("invalid cron range end '{b}'"))?;
            if sa < min || sb > max || sa > sb {
                return Err(format!(
                    "cron range '{range_part}' out of bounds {min}..={max}"
                ));
            }
            (sa, sb)
        } else {
            let v: usize = range_part
                .parse()
                .map_err(|_| format!("invalid cron value '{range_part}'"))?;
            if v < min || v > max {
                return Err(format!("cron value '{v}' out of bounds {min}..={max}"));
            }
            if part.contains('/') {
                (v, max)
            } else {
                (v, v)
            }
        };

        let mut cur = start;
        while cur <= end {
            if let Some(slot) = out.get_mut(cur) {
                *slot = true;
                matched_any = true;
            }
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    if !matched_any {
        return Err(format!("cron field '{field}' matched no values"));
    }
    Ok(())
}

// ── 2. Token-Bucket Rate Limiter ──────────────────────────────────────────────

/// Smooth-refill token-bucket rate limiter supporting `rate_limit_per_min` on any native loop.
/// Burst capacity is `max(1, min(rate_per_min, concurrency))`.
#[derive(Debug)]
pub struct TokenBucket {
    rate_per_sec: f64,
    capacity: f64,
    state: tokio::sync::Mutex<TokenBucketState>,
}

#[derive(Debug)]
struct TokenBucketState {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub fn new(rate_per_min: u32, concurrency: u32) -> Self {
        let rate = rate_per_min.max(1);
        let burst = rate.min(concurrency.max(1)).max(1) as f64;
        Self {
            rate_per_sec: (rate as f64) / 60.0,
            capacity: burst,
            state: tokio::sync::Mutex::new(TokenBucketState {
                tokens: burst,
                last_refill: Instant::now(),
            }),
        }
    }

    /// Acquires one token, sleeping smoothly if depleted. Returns `false` if interrupted by shutdown.
    pub async fn acquire(&self, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
        loop {
            let wait_dur = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(st.last_refill).as_secs_f64();
                if elapsed > 0.0 {
                    st.tokens = (st.tokens + elapsed * self.rate_per_sec).min(self.capacity);
                    st.last_refill = now;
                }
                if st.tokens >= 1.0 {
                    st.tokens -= 1.0;
                    return true;
                }
                let needed = (1.0 - st.tokens) / self.rate_per_sec;
                Duration::from_secs_f64(needed.clamp(0.005, 60.0))
            };

            tokio::select! {
                _ = tokio::time::sleep(wait_dur) => {}
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        return false;
                    }
                }
            }
        }
    }
}

// ── 3. PTY Prompt Sanitizer & Idle Detection ──────────────────────────────────

/// Strips ESC (`0x1b`), bracketed-paste escape markers (`\x1b[200~`, `\x1b[201~`), CSI/OSC
/// sequences, and C0/C1 control characters (preserving `\n` and `\t`) from untrusted text
/// before injecting into a live PTY.
pub fn sanitize_prompt_for_pty(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let bytes = normalized.as_bytes();
    let mut cleaned = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            // Strip complete CSI (\x1b[ ... final), OSC (\x1b] ... BEL/ST), or 2-byte ESC sequence.
            if i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'[' => {
                        i += 2;
                        while i < bytes.len() {
                            let c = bytes[i];
                            i += 1;
                            if (0x40..=0x7e).contains(&c) {
                                break;
                            }
                        }
                        continue;
                    }
                    b']' => {
                        i += 2;
                        while i < bytes.len() {
                            if bytes[i] == 0x07 {
                                i += 1;
                                break;
                            }
                            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    _ => {
                        i += 2;
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }
        cleaned.push(b);
        i += 1;
    }

    let utf8 = String::from_utf8_lossy(&cleaned);
    utf8.chars()
        .filter(|&c| {
            c == '\n'
                || c == '\t'
                || (!c.is_control() && c != '\x1b' && c != '\u{2028}' && c != '\u{2029}')
        })
        .collect()
}

/// Delivers sanitized untrusted text to a live PTY safely:
/// - Always re-sanitizes through `sanitize_prompt_for_pty` so control chars/ESC/CSI/OSC
///   can never slip past a caller.
/// - When DECSET 2004 bracketed paste is enabled on `target`, sends `sanitized` via
///   `write_paste` (wrapping in `\x1b[200~...\x1b[201~`).
/// - Otherwise (e.g. raw `sh` without bracketed paste), flattens all line breaks
///   (`\r`, `\n`, `\u{0085}`, `\u{2028}`, `\u{2029}`) to single spaces so multi-line
///   untrusted text can NEVER execute injected shell commands.
/// Always pauses 50ms before sending a single `\r` submit keypress so Ink/Codex/OpenCode TUIs
/// never coalesce `\x1b[201~` and `\r` in a single read().
async fn deliver_sanitized_to_pty(
    pty: &PtyManager,
    target: &str,
    sanitized: &str,
) -> Result<usize, lattice_pty::PtyError> {
    let clean = sanitize_prompt_for_pty(sanitized);
    let payload = if pty.bracketed_paste_enabled(target) {
        clean
    } else {
        clean.replace(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'], " ")
    };
    let len = payload.len().saturating_add(1);
    pty.write_paste(target, &payload)?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    pty.write_input(target, b"\r")?;
    Ok(len)
}

/// Checks whether a live local PTY seat is currently idle:
/// - Must be alive in `PtyManager`
/// - `osc7501_state` must NOT be actively busy (`"working"`, `"running"`, `"busy"`)
///   AND must NOT be waiting on a permission/approval prompt (`"blocked"`, `"approval"`, `"permission"`, `"question"`)
/// - `last_output_epoch_ms` must have been quiet for at least `idle_grace_ms`
pub fn is_seat_idle(pty: &PtyManager, seat_id: &str, idle_grace_ms: u64) -> bool {
    if !pty.is_alive(seat_id) {
        return false;
    }
    if let Some(state) = pty.osc7501_state(seat_id) {
        let low = state.trim().to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "working"
                | "running"
                | "busy"
                | "blocked"
                | "approval"
                | "permission"
                | "question"
                | "waiting_approval"
        ) {
            return false;
        }
    }
    let Some(last_out_ms) = pty.last_output_epoch_ms(seat_id) else {
        return false;
    };
    let elapsed_ms = now_epoch_ms().saturating_sub(last_out_ms);
    elapsed_ms >= i64::try_from(idle_grace_ms).unwrap_or(i64::MAX)
}

// ── 4. Pure-Rust Polling File Watcher & Strict Canonical Path Jail ────────────

const FORBIDDEN_WATCH_ROOTS: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/etc",
    "/root",
    "/private/etc",
    "/private/var/root",
    "/System",
    "/Library/Keychains",
];
const FORBIDDEN_WATCH_COMPONENTS: &[&str] = &[".ssh", ".gnupg", ".aws"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileFingerprint {
    Sha256(String),
    Meta { len: u64, mtime_ms: i64 },
}

impl FileFingerprint {
    fn as_key_part(&self) -> String {
        match self {
            FileFingerprint::Sha256(h) => h.chars().take(16).collect(),
            FileFingerprint::Meta { len, mtime_ms } => format!("{len}-{mtime_ms}"),
        }
    }

    fn as_display(&self) -> String {
        match self {
            FileFingerprint::Sha256(h) => format!("sha256:{h}"),
            FileFingerprint::Meta { len, mtime_ms } => format!("meta:{len}:{mtime_ms}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileSnapshotEntry {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub watch_root: PathBuf,
    pub fingerprint: FileFingerprint,
    pub size_bytes: u64,
    pub mtime_ms: i64,
}

#[derive(Debug, Clone)]
pub struct FileWatchEvent {
    pub kind: &'static str, // "created" | "modified" | "deleted"
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub watch_root: PathBuf,
    pub fingerprint: FileFingerprint,
    pub size_bytes: u64,
    pub mtime_ms: i64,
}

fn canonicalize_data_dir(data_dir: &Path) -> PathBuf {
    fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf())
}

fn forbidden_lattice_dirs(data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(6);
    dirs.push(canonicalize_data_dir(data_dir));
    dirs.push(canonicalize_data_dir(&lattice_ipc::tls::default_tls_dir()));
    dirs.push(canonicalize_data_dir(&lattice_ipc::default_runtime_dir()));
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        dirs.push(canonicalize_data_dir(
            &PathBuf::from(xdg.trim()).join("lattice").join("tailcat"),
        ));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let h = PathBuf::from(home.trim());
        dirs.push(canonicalize_data_dir(
            &h.join(".config").join("lattice").join("tailcat"),
        ));
        dirs.push(canonicalize_data_dir(
            &h.join("Library")
                .join("Application Support")
                .join("Lattice"),
        ));
    }
    dirs
}

fn has_forbidden_component(path: &Path) -> bool {
    path.components().any(|comp| {
        if let Component::Normal(os) = comp
            && let Some(s) = os.to_str()
        {
            return FORBIDDEN_WATCH_COMPONENTS
                .iter()
                .any(|f| s.eq_ignore_ascii_case(f));
        }
        false
    })
}

fn canonical_home_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let trimmed = home.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(canonicalize_data_dir(Path::new(trimmed)))
}

fn is_forbidden_broad_root(canonical: &Path) -> Option<&'static str> {
    if canonical == Path::new("/") {
        return Some("root '/'");
    }
    if canonical == Path::new("/home") || canonical == Path::new("/Users") {
        return Some("users home base directory");
    }
    if let Some(home_canon) = canonical_home_dir()
        && canonical == home_canon
    {
        return Some("$HOME directory");
    }
    None
}

/// Validates and canonicalizes a `file_watch` target path against the strict canonical path jail.
/// Rejects `/`, `$HOME`, `/home`, `/Users`, `/proc`, `/sys`, `/dev`, `/etc`, `/root`, `/.ssh`,
/// `/.gnupg`, `/.aws`, non-regular/non-dir special files (FIFOs, devices, sockets), and
/// Lattice's own `data_dir`, `tls_dir`, `tailcat` key dir, and `runtime_dir` (and any subdir inside them).
pub fn validate_watch_path(raw_path: &str, data_dir: &Path) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("watch_path cannot be empty or contain control characters".into());
    }
    let raw = Path::new(trimmed);
    if has_forbidden_component(raw) {
        return Err(format!(
            "watch_path '{trimmed}' rejected by path jail (forbidden sensitive directory)"
        ));
    }
    let canonical = fs::canonicalize(raw)
        .map_err(|e| format!("watch_path '{trimmed}' cannot be canonicalized: {e}"))?;

    if let Some(reason) = is_forbidden_broad_root(&canonical) {
        return Err(format!(
            "watch_path '{}' rejected by path jail ({reason} cannot be watched)",
            canonical.display()
        ));
    }
    for root in FORBIDDEN_WATCH_ROOTS {
        let literal = Path::new(root);
        let resolved = fs::canonicalize(literal).unwrap_or_else(|_| literal.to_path_buf());
        if canonical == literal
            || canonical.starts_with(literal)
            || canonical == resolved
            || canonical.starts_with(&resolved)
        {
            return Err(format!(
                "watch_path '{}' rejected by path jail (forbidden system root '{root}')",
                canonical.display()
            ));
        }
    }
    if has_forbidden_component(&canonical) {
        return Err(format!(
            "watch_path '{}' rejected by path jail (forbidden sensitive directory)",
            canonical.display()
        ));
    }
    for forbidden_dir in forbidden_lattice_dirs(data_dir) {
        if canonical == forbidden_dir || canonical.starts_with(&forbidden_dir) {
            return Err(format!(
                "watch_path '{}' rejected by path jail (cannot watch Lattice internal directory)",
                canonical.display()
            ));
        }
    }
    let meta = fs::symlink_metadata(&canonical)
        .map_err(|e| format!("watch_path '{}' cannot be stat'd: {e}", canonical.display()))?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(format!(
            "watch_path '{}' rejected by path jail (must be a regular file or directory, not FIFO/device/socket)",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn compile_glob_regex(glob: &str) -> Result<Regex, String> {
    let trimmed = glob.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err(format!("invalid watch glob '{glob}'"));
    }
    let mut pat = String::with_capacity(trimmed.len() * 2 + 4);
    pat.push('^');
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    pat.push_str(".*");
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        pat.push_str("/?");
                        i += 1;
                    }
                    continue;
                }
                pat.push_str("[^/]*");
            }
            '?' => pat.push_str("[^/]"),
            c => {
                let s = c.to_string();
                pat.push_str(&regex::escape(&s));
            }
        }
        i += 1;
    }
    pat.push('$');
    RegexBuilder::new(&pat)
        .size_limit(256 * 1024)
        .dfa_size_limit(256 * 1024)
        .build()
        .map_err(|e| format!("failed to compile watch glob '{glob}': {e}"))
}

fn compile_watch_filters(
    globs: &[String],
    regex_opt: Option<&str>,
) -> Result<(Vec<Regex>, Option<Regex>), String> {
    let mut glob_res = Vec::with_capacity(globs.len());
    for g in globs {
        let t = g.trim();
        if !t.is_empty() {
            glob_res.push(compile_glob_regex(t)?);
        }
    }
    let extra_re = match regex_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pat) => {
            if pat.len() > 1024 || pat.bytes().any(|b| b == 0) {
                return Err("watch regex pattern invalid or exceeds 1024 bytes".into());
            }
            Some(
                RegexBuilder::new(pat)
                    .size_limit(512 * 1024)
                    .dfa_size_limit(512 * 1024)
                    .nest_limit(64)
                    .build()
                    .map_err(|e| format!("invalid watch regex '{pat}': {e}"))?,
            )
        }
        None => None,
    };
    Ok((glob_res, extra_re))
}

fn matches_watch_filters(
    rel_path: &str,
    file_name: &str,
    glob_res: &[Regex],
    extra_re: Option<&Regex>,
) -> bool {
    if !glob_res.is_empty()
        && !glob_res
            .iter()
            .any(|re| re.is_match(rel_path) || re.is_match(file_name))
    {
        return false;
    }
    if let Some(re) = extra_re
        && !(re.is_match(rel_path) || re.is_match(file_name))
    {
        return false;
    }
    true
}

fn compute_file_fingerprint(path: &Path, len: u64, mtime_ms: i64) -> Result<FileFingerprint, String> {
    if len <= MAX_WATCH_HASH_BYTES {
        #[cfg(unix)]
        let bytes = {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            // O_NOFOLLOW defeats symlink swaps; O_NONBLOCK prevents blocking forever on FIFOs/devices
            // before `file.metadata()` verifies `is_file()` via fstat on the opened descriptor.
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|e| format!("failed to open '{}' with O_NOFOLLOW: {e}", path.display()))?;
            let meta = file
                .metadata()
                .map_err(|e| format!("failed to stat opened '{}': {e}", path.display()))?;
            if !meta.is_file() {
                return Err(format!("'{}' is not a regular file", path.display()));
            }
            let mut buf = Vec::new();
            file.take(MAX_WATCH_HASH_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("failed to read '{}' for hashing: {e}", path.display()))?;
            if buf.len() as u64 > MAX_WATCH_HASH_BYTES {
                return Ok(FileFingerprint::Meta {
                    len: meta.len(),
                    mtime_ms,
                });
            }
            buf
        };
        #[cfg(not(unix))]
        let bytes = {
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("failed to stat '{}': {e}", path.display()))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!("'{}' is not a regular file", path.display()));
            }
            fs::read(path)
                .map_err(|e| format!("failed to read '{}' for hashing: {e}", path.display()))?
        };
        Ok(FileFingerprint::Sha256(sha256_hex(&bytes)))
    } else {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("failed to stat '{}': {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("'{}' is not a regular file", path.display()));
        }
        Ok(FileFingerprint::Meta { len, mtime_ms })
    }
}

fn metadata_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Scans validated watch paths synchronously (intended for `tokio::task::spawn_blocking`),
/// skipping all symlinks, enforcing the 10,000-file cap and 16 MiB hash cap, and skipping
/// Lattice's internal directories and forbidden dotdirs even during recursive traversal.
pub fn scan_watch_paths_blocking(
    raw_paths: &[String],
    recursive: bool,
    globs: &[String],
    regex_opt: Option<&str>,
    data_dir: &Path,
) -> Result<BTreeMap<String, FileSnapshotEntry>, String> {
    scan_watch_paths_with_root_blocking(raw_paths, recursive, globs, regex_opt, data_dir, None)
}

/// Same as `scan_watch_paths_blocking`, additionally enforcing `allowed_root` containment
/// on every poll tick (defeating symlink re-pointing TOCTOU between ticks).
pub fn scan_watch_paths_with_root_blocking(
    raw_paths: &[String],
    recursive: bool,
    globs: &[String],
    regex_opt: Option<&str>,
    data_dir: &Path,
    allowed_root: Option<&Path>,
) -> Result<BTreeMap<String, FileSnapshotEntry>, String> {
    if raw_paths.is_empty() {
        return Err("file_watch loop requires at least one watch_path".into());
    }
    let (glob_res, extra_re) = compile_watch_filters(globs, regex_opt)?;
    let forbidden_dirs = forbidden_lattice_dirs(data_dir);
    let allowed_root_canon = match allowed_root {
        Some(ar) => {
            let canon = fs::canonicalize(ar).map_err(|e| {
                format!(
                    "watch _allowed_root '{}' cannot be canonicalized: {e}",
                    ar.display()
                )
            })?;
            if let Some(reason) = is_forbidden_broad_root(&canon) {
                return Err(format!(
                    "watch _allowed_root '{}' rejected by path jail ({reason} fallback forbidden)",
                    canon.display()
                ));
            }
            Some(canon)
        }
        None => None,
    };
    let multi_root = raw_paths.len() > 1;

    let mut validated_roots = Vec::with_capacity(raw_paths.len());
    for rp in raw_paths {
        let canonical = validate_watch_path(rp, data_dir)?;
        if let Some(ref allowed) = allowed_root_canon
            && !canonical.starts_with(allowed)
        {
            return Err(format!(
                "watch_path '{}' escapes _allowed_root '{}'",
                canonical.display(),
                allowed.display()
            ));
        }
        let raw_meta = fs::symlink_metadata(rp.trim())
            .map_err(|e| format!("watch_path '{rp}' symlink_metadata failed: {e}"))?;
        if raw_meta.file_type().is_symlink() {
            return Err(format!(
                "watch_path '{rp}' rejected by path jail (symlinks are not permitted)"
            ));
        }
        if !raw_meta.is_dir() && !raw_meta.is_file() {
            return Err(format!(
                "watch_path '{rp}' rejected by path jail (must be regular file or directory)"
            ));
        }
        validated_roots.push(canonical);
    }

    let mut snapshot = BTreeMap::new();
    let mut visited_files = 0usize;

    for root in validated_roots {
        let Ok(root_meta) = fs::symlink_metadata(&root) else {
            continue;
        };
        if root_meta.file_type().is_symlink() {
            continue;
        }
        if root_meta.is_file() {
            if visited_files >= MAX_WATCH_FILES {
                break;
            }
            let file_name = root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let rel = file_name.clone();
            if matches_watch_filters(&rel, &file_name, &glob_res, extra_re.as_ref()) {
                let len = root_meta.len();
                let mtime_ms = metadata_mtime_ms(&root_meta);
                if let Ok(fp) = compute_file_fingerprint(&root, len, mtime_ms) {
                    let key = if multi_root {
                        root.display().to_string()
                    } else {
                        rel.clone()
                    };
                    snapshot.insert(
                        key,
                        FileSnapshotEntry {
                            abs_path: root.clone(),
                            rel_path: rel,
                            watch_root: root.clone(),
                            fingerprint: fp,
                            size_bytes: len,
                            mtime_ms,
                        },
                    );
                    visited_files += 1;
                }
            }
            continue;
        }

        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if visited_files >= MAX_WATCH_FILES {
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for ent in entries.flatten() {
                if visited_files >= MAX_WATCH_FILES {
                    break;
                }
                let p = ent.path();
                // Reject symlinks strictly via symlink_metadata
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if has_forbidden_component(&p) {
                    continue;
                }
                if forbidden_dirs
                    .iter()
                    .any(|fd| p == *fd || p.starts_with(fd))
                {
                    continue;
                }
                if let Some(ref allowed) = allowed_root_canon
                    && !p.starts_with(allowed)
                {
                    continue;
                }
                if meta.is_dir() {
                    if recursive {
                        stack.push(p);
                    }
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }

                visited_files += 1;
                let rel_path = p
                    .strip_prefix(&root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let file_name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if !matches_watch_filters(&rel_path, file_name, &glob_res, extra_re.as_ref()) {
                    continue;
                }
                let len = meta.len();
                let mtime_ms = metadata_mtime_ms(&meta);
                if let Ok(fp) = compute_file_fingerprint(&p, len, mtime_ms) {
                    let key = if multi_root {
                        p.display().to_string()
                    } else {
                        rel_path.clone()
                    };
                    snapshot.insert(
                        key,
                        FileSnapshotEntry {
                            abs_path: p,
                            rel_path,
                            watch_root: root.clone(),
                            fingerprint: fp,
                            size_bytes: len,
                            mtime_ms,
                        },
                    );
                }
            }
        }
    }

    Ok(snapshot)
}

pub fn diff_file_snapshots(
    prev: &BTreeMap<String, FileSnapshotEntry>,
    curr: &BTreeMap<String, FileSnapshotEntry>,
) -> Vec<FileWatchEvent> {
    let mut events = Vec::new();
    for (k, entry) in curr {
        match prev.get(k) {
            None => events.push(FileWatchEvent {
                kind: "created",
                abs_path: entry.abs_path.clone(),
                rel_path: entry.rel_path.clone(),
                watch_root: entry.watch_root.clone(),
                fingerprint: entry.fingerprint.clone(),
                size_bytes: entry.size_bytes,
                mtime_ms: entry.mtime_ms,
            }),
            Some(old) if old.fingerprint != entry.fingerprint => events.push(FileWatchEvent {
                kind: "modified",
                abs_path: entry.abs_path.clone(),
                rel_path: entry.rel_path.clone(),
                watch_root: entry.watch_root.clone(),
                fingerprint: entry.fingerprint.clone(),
                size_bytes: entry.size_bytes,
                mtime_ms: entry.mtime_ms,
            }),
            Some(_) => {}
        }
    }
    for (k, old) in prev {
        if !curr.contains_key(k) {
            events.push(FileWatchEvent {
                kind: "deleted",
                abs_path: old.abs_path.clone(),
                rel_path: old.rel_path.clone(),
                watch_root: old.watch_root.clone(),
                fingerprint: old.fingerprint.clone(),
                size_bytes: old.size_bytes,
                mtime_ms: old.mtime_ms,
            });
        }
    }
    events
}

// ── 5. Native Per-Seat Event-Driven Mailbox Hub & Runtime Context ─────────────

const NATIVE_CONSUMER_TTL_MS: i64 = 10 * 60 * 1000;
const WAKE_NUDGE_COOLDOWN_MS: i64 = 3_000;

struct SeatMailboxSlot {
    notify: Arc<Notify>,
    inbox_seq: AtomicU64,
    mcp_connected_epoch_ms: AtomicI64,
    active_waiters: AtomicUsize,
    active_mcp_sessions: AtomicUsize,
    ever_mcp_connected: AtomicBool,
    last_nudge_epoch_ms: AtomicI64,
}

impl SeatMailboxSlot {
    fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            inbox_seq: AtomicU64::new(0),
            mcp_connected_epoch_ms: AtomicI64::new(0),
            active_waiters: AtomicUsize::new(0),
            active_mcp_sessions: AtomicUsize::new(0),
            ever_mcp_connected: AtomicBool::new(false),
            last_nudge_epoch_ms: AtomicI64::new(0),
        }
    }
}

struct SeatMailboxHubInner {
    slots: Mutex<HashMap<String, Arc<SeatMailboxSlot>>>,
    presence_notify: Arc<Notify>,
    seq_writer_tx: Option<std::sync::mpsc::SyncSender<(String, u64)>>,
}

/// Pure-Rust per-seat event-driven mailbox wakeup hub:
/// - Wakes `msg.wait` waiters in `<100 µs` via `tokio::sync::Notify` (zero polling, zero PTY)
/// - Updates an 8-byte atomic `<runtime_dir>/inbox-seq/<seat>.seq` file so native harness hooks
///   (`PostToolUse` / `UserPromptSubmit` / `Stop`) detect unread messages in `<50 µs`
/// - Tracks native MCP/hook consumers so structured mailbox messages never dump raw payloads to PTY
#[derive(Clone)]
pub struct SeatMailboxHub {
    inner: Arc<SeatMailboxHubInner>,
}

impl Default for SeatMailboxHub {
    fn default() -> Self {
        Self::new(None)
    }
}

/// Cancel-safe RAII waiter registration for `msg.wait`.
pub struct SeatWaiterGuard {
    slot: Arc<SeatMailboxSlot>,
}

impl SeatWaiterGuard {
    pub fn notify_handle(&self) -> Arc<Notify> {
        self.slot.notify.clone()
    }

    pub fn current_seq(&self) -> u64 {
        self.slot.inbox_seq.load(Ordering::Acquire)
    }
}

impl Drop for SeatWaiterGuard {
    fn drop(&mut self) {
        self.slot.active_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Cancel-safe RAII live MCP session presence guard bound to a `control.sock` connection.
/// The instant a teammate's MCP server exits, `Drop` flips its live presence offline and wakes
/// any peers waiting on it so they never stall waiting for a disconnected teammate.
pub struct SeatSessionGuard {
    slot: Arc<SeatMailboxSlot>,
    presence_notify: Arc<Notify>,
}

impl Drop for SeatSessionGuard {
    fn drop(&mut self) {
        self.slot.active_mcp_sessions.fetch_sub(1, Ordering::AcqRel);
        self.presence_notify.notify_waiters();
    }
}

fn sanitize_seq_filename(seat_id: &str) -> String {
    let cleaned: String = seat_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if cleaned.is_empty() {
        "seat".to_string()
    } else {
        cleaned
    }
}

impl SeatMailboxHub {
    pub fn new(runtime_dir: Option<PathBuf>) -> Self {
        let seq_dir = runtime_dir.map(|d| d.join("inbox-seq"));
        let seq_writer_tx = if let Some(ref dir) = seq_dir {
            let _ = lattice_core::platform::ensure_private_dir(dir);
            let dir_bg = dir.clone();
            let (tx, rx) = std::sync::mpsc::sync_channel::<(String, u64)>(2048);
            let _ = std::thread::Builder::new()
                .name("lattice-inbox-seq-writer".to_string())
                .spawn(move || {
                    let mut pending: HashMap<String, u64> = HashMap::new();
                    while let Ok((seat, seq)) = rx.recv() {
                        pending.insert(seat, seq);
                        while let Ok((more_seat, more_seq)) = rx.try_recv() {
                            pending.insert(more_seat, more_seq);
                        }
                        for (s, v) in pending.drain() {
                            let path = dir_bg.join(format!("{}.seq", sanitize_seq_filename(&s)));
                            let payload = format!("{v}\n");
                            let _ = std::fs::write(&path, payload.as_bytes());
                        }
                    }
                });
            Some(tx)
        } else {
            None
        };
        Self {
            inner: Arc::new(SeatMailboxHubInner {
                slots: Mutex::new(HashMap::new()),
                presence_notify: Arc::new(Notify::new()),
                seq_writer_tx,
            }),
        }
    }

    fn slot_for(&self, seat_id: &str) -> Arc<SeatMailboxSlot> {
        let key = seat_id.trim().to_ascii_lowercase();
        let mut map = self.inner.slots.lock().unwrap();
        map.entry(key)
            .or_insert_with(|| Arc::new(SeatMailboxSlot::new()))
            .clone()
    }

    /// Bumps the seat's inbox sequence, wakes all parked `msg.wait` waiters FIRST (<5 µs!),
    /// and enqueues a coalesced background `.seq` hook-file update so `msg.send` NEVER blocks
    /// a Tokio async worker thread on filesystem syscalls under heavy swarm load.
    pub fn notify_seat(&self, seat_id: &str) -> u64 {
        let slot = self.slot_for(seat_id);
        let next_seq = slot.inbox_seq.fetch_add(1, Ordering::AcqRel) + 1;
        // Wake in-memory waiters BEFORE touching disk so wakeup latency stays sub-millisecond!
        slot.notify.notify_waiters();
        if let Some(ref tx) = self.inner.seq_writer_tx {
            let _ = tx.try_send((seat_id.to_string(), next_seq));
        }
        next_seq
    }

    /// Binds a live MCP session to `seat_id` for the lifetime of the returned guard.
    pub fn register_mcp_session(&self, seat_id: &str) -> SeatSessionGuard {
        let slot = self.slot_for(seat_id);
        slot.ever_mcp_connected.store(true, Ordering::Release);
        slot.active_mcp_sessions.fetch_add(1, Ordering::AcqRel);
        slot.mcp_connected_epoch_ms
            .store(now_epoch_ms(), Ordering::Release);
        self.inner.presence_notify.notify_waiters();
        SeatSessionGuard {
            slot,
            presence_notify: self.inner.presence_notify.clone(),
        }
    }

    /// Returns `Some(true)` if an MCP session is currently connected to `seat_id`,
    /// `Some(false)` if an MCP session previously connected and has now disconnected,
    /// or `None` if no MCP session has ever attached to `seat_id`.
    pub fn is_mcp_online(&self, seat_id: &str) -> Option<bool> {
        let key = seat_id.trim().to_ascii_lowercase();
        let map = self.inner.slots.lock().unwrap();
        let slot = map.get(&key)?;
        if slot.active_mcp_sessions.load(Ordering::Acquire) > 0 {
            Some(true)
        } else if slot.ever_mcp_connected.load(Ordering::Acquire) {
            Some(false)
        } else {
            None
        }
    }

    pub fn presence_notify(&self) -> Arc<Notify> {
        self.inner.presence_notify.clone()
    }

    /// Immediately marks a closed pane/seat offline and wakes all waiting peers in `<1ms`
    /// so `msg.wait` never stalls waiting for a pane that was closed mid-wait.
    pub fn mark_seat_closed(&self, seat_id: &str) {
        let key = seat_id.trim();
        if key.is_empty() {
            return;
        }
        let slot = self.slot_for(key);
        slot.ever_mcp_connected.store(true, Ordering::Release);
        slot.active_mcp_sessions.store(0, Ordering::Release);
        self.inner.presence_notify.notify_waiters();
    }

    /// Records that `seat_id` is actively reading its mailbox natively via MCP / hooks / `msg.inbox`.
    pub fn mark_consumer_active(&self, seat_id: &str) {
        let slot = self.slot_for(seat_id);
        slot.mcp_connected_epoch_ms
            .store(now_epoch_ms(), Ordering::Release);
    }

    /// Registers an active `msg.wait` waiter on `seat_id` (also marks it a native consumer).
    pub fn register_waiter(&self, seat_id: &str) -> SeatWaiterGuard {
        let slot = self.slot_for(seat_id);
        slot.mcp_connected_epoch_ms
            .store(now_epoch_ms(), Ordering::Release);
        slot.active_waiters.fetch_add(1, Ordering::AcqRel);
        SeatWaiterGuard { slot }
    }

    pub fn has_active_waiter(&self, seat_id: &str) -> bool {
        let key = seat_id.trim().to_ascii_lowercase();
        self.inner
            .slots
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|s| s.active_waiters.load(Ordering::Acquire) > 0)
    }

    /// Single-lock snapshot of `(mcp_online, has_active_waiter, is_native_consumer)` for every
    /// tracked seat. Eliminates O(N) mutex contention during 400-agent discovery (`msg.peers`/`msg.whoami`).
    pub fn batch_presence_snapshot(&self) -> HashMap<String, (Option<bool>, bool, bool)> {
        let now = now_epoch_ms();
        let map = self.inner.slots.lock().unwrap();
        let mut out = HashMap::with_capacity(map.len());
        for (key, slot) in map.iter() {
            let mcp_online = if slot.active_mcp_sessions.load(Ordering::Acquire) > 0 {
                Some(true)
            } else if slot.ever_mcp_connected.load(Ordering::Acquire) {
                Some(false)
            } else {
                None
            };
            let waiting = slot.active_waiters.load(Ordering::Acquire) > 0;
            let native = waiting || {
                let last = slot.mcp_connected_epoch_ms.load(Ordering::Acquire);
                last > 0 && now.saturating_sub(last) <= NATIVE_CONSUMER_TTL_MS
            };
            out.insert(key.clone(), (mcp_online, waiting, native));
        }
        out
    }

    pub fn is_native_consumer(&self, seat_id: &str) -> bool {
        let key = seat_id.trim().to_ascii_lowercase();
        let now = now_epoch_ms();
        self.inner.slots.lock().unwrap().get(&key).is_some_and(|s| {
            if s.active_waiters.load(Ordering::Acquire) > 0 {
                return true;
            }
            let last = s.mcp_connected_epoch_ms.load(Ordering::Acquire);
            last > 0 && now.saturating_sub(last) <= NATIVE_CONSUMER_TTL_MS
        })
    }

    pub fn inbox_seq(&self, seat_id: &str) -> u64 {
        let key = seat_id.trim().to_ascii_lowercase();
        self.inner
            .slots
            .lock()
            .unwrap()
            .get(&key)
            .map(|s| s.inbox_seq.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Rate-limits Tier 4 PTY wake nudges per seat (at most 1 nudge per 3 seconds).
    pub fn try_claim_wake_nudge(&self, seat_id: &str) -> bool {
        let slot = self.slot_for(seat_id);
        let now = now_epoch_ms();
        let prev = slot.last_nudge_epoch_ms.load(Ordering::Acquire);
        if prev > 0 && now.saturating_sub(prev) < WAKE_NUDGE_COOLDOWN_MS {
            return false;
        }
        slot.last_nudge_epoch_ms
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Clone)]
pub struct LoopRuntimeContext {
    pub store: Arc<Mutex<Storage>>,
    pub pty: PtyManager,
    pub engine: Option<ExecutionEngine>,
    pub queue_notify: Arc<Notify>,
    pub mailbox_hub: SeatMailboxHub,
    pub federation: FederationClient,
    pub data_dir: PathBuf,
    pub machine_id: String,
}

#[derive(Debug)]
pub enum ActionError {
    Retryable { delay_ms: u64, message: String },
    Fatal(String),
}

impl ActionError {
    fn message(&self) -> &str {
        match self {
            ActionError::Retryable { message, .. } => message,
            ActionError::Fatal(m) => m,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActionExecutionOutcome {
    pub result: Value,
    pub items_out: u64,
    pub jobs_enqueued: u64,
}

fn is_local_machine(machine_opt: Option<&str>, local_machine_id: &str) -> bool {
    match machine_opt.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(m) => m.eq_ignore_ascii_case("local") || m.eq_ignore_ascii_case(local_machine_id),
    }
}

fn resolve_action_kind(action: &LoopActionConfig) -> String {
    if let Some(ref k) = action.kind {
        let norm = k.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            return norm;
        }
    }
    if !action.routes.is_empty() {
        return "route".to_string();
    }
    if action
        .extra
        .get("harness")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return "agent".to_string();
    }
    if action.adapter.is_some() {
        return "adapter_invoke".to_string();
    }
    if action.bundle_id.is_some() {
        return "bundle_run".to_string();
    }
    if action.agent_target.is_some() {
        if action
            .extra
            .get("direct_pty")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return "agent".to_string();
        }
        return "agent_message".to_string();
    }
    if action.target_queue.is_some() {
        return "queue_push".to_string();
    }
    "noop".to_string()
}

fn render_optional_idempotency(
    template: Option<&str>,
    payload: &Value,
    default_key: Option<&str>,
) -> Result<Option<String>, ActionError> {
    if let Some(tpl) = template.map(str::trim).filter(|s| !s.is_empty()) {
        let rendered = render_string_template(tpl, payload)
            .map_err(|e| ActionError::Fatal(format!("idempotency template failed: {e}")))?;
        let trimmed = rendered.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_string()));
        }
    }
    Ok(default_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from))
}

fn render_prompt_text(action: &LoopActionConfig, payload: &Value) -> Result<String, ActionError> {
    let tpl_opt = action
        .message_template
        .as_deref()
        .or_else(|| action.extra.get("prompt_template").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(tpl) = tpl_opt {
        return render_string_template(tpl, payload)
            .map_err(|e| ActionError::Fatal(format!("message_template render failed: {e}")));
    }
    if let Some(s) = payload
        .get("prompt")
        .or_else(|| payload.get("text"))
        .or_else(|| payload.get("message"))
        .and_then(|v| v.as_str())
    {
        return Ok(s.to_string());
    }
    if let Some(s) = payload.as_str() {
        return Ok(s.to_string());
    }
    serde_json::to_string(payload)
        .map_err(|e| ActionError::Fatal(format!("failed to serialize action payload: {e}")))
}

#[derive(Debug, Clone, Default)]
struct LoopLineage {
    depth: u32,
    chain: Vec<String>,
}

impl LoopLineage {
    fn from_job_metadata(meta: &Value) -> Self {
        let depth = meta
            .get("_loop_depth")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let chain = meta
            .get("_loop_chain")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .take(MAX_QUEUE_LOOP_DEPTH as usize + 2)
                    .collect()
            })
            .unwrap_or_default();
        Self { depth, chain }
    }

    fn advance(&self, loop_name: &str) -> Result<Self, ActionError> {
        let next_depth = self.depth.saturating_add(1);
        if next_depth > MAX_QUEUE_LOOP_DEPTH {
            return Err(ActionError::Fatal(format!(
                "queue loop amplification blocked: hop depth {next_depth} exceeds maximum ({MAX_QUEUE_LOOP_DEPTH}) on loop '{loop_name}'"
            )));
        }
        let self_reentries = self.chain.iter().filter(|n| n.as_str() == loop_name).count();
        if self_reentries >= MAX_SELF_LOOP_REENTRIES {
            return Err(ActionError::Fatal(format!(
                "self-triggering queue loop amplification blocked: loop '{loop_name}' re-entered {self_reentries} times (max {MAX_SELF_LOOP_REENTRIES})"
            )));
        }
        let mut next_chain = self.chain.clone();
        next_chain.push(loop_name.to_string());
        Ok(Self {
            depth: next_depth,
            chain: next_chain,
        })
    }

    fn stamp_metadata(&self, mut meta: Value) -> Value {
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("_loop_depth".to_string(), json!(self.depth));
            obj.insert("_loop_chain".to_string(), json!(self.chain));
            meta
        } else {
            json!({
                "meta": meta,
                "_loop_depth": self.depth,
                "_loop_chain": self.chain,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn push_target_queue_ref(
    ctx: &LoopRuntimeContext,
    loop_name: &str,
    lineage: &LoopLineage,
    fanout_count: &mut usize,
    raw_target: &str,
    lane: Option<String>,
    job_type: Option<String>,
    payload: Value,
    priority: Option<i32>,
    idempotency_key: Option<String>,
    metadata: Value,
) -> Result<Value, ActionError> {
    if *fanout_count >= MAX_LOOP_ACTION_FANOUT {
        return Err(ActionError::Fatal(format!(
            "queue loop fan-out limit exceeded (max {MAX_LOOP_ACTION_FANOUT} enqueues per execution on loop '{loop_name}')"
        )));
    }
    let next_lineage = lineage.advance(loop_name)?;
    let stamped_meta = next_lineage.stamp_metadata(metadata);
    let qref = parse_machine_queue_ref(raw_target)
        .map_err(|e| ActionError::Fatal(format!("invalid target_queue '{raw_target}': {e}")))?;
    let input = WorkQueuePushInput {
        queue: qref.queue.clone(),
        lane,
        job_type,
        payload,
        priority,
        delay_ms: None,
        ttl_ms: None,
        max_attempts: None,
        idempotency_key,
        origin_machine_id: Some(ctx.machine_id.clone()),
        metadata: stamped_meta,
    };
    let is_local = is_local_machine(qref.machine.as_deref(), &ctx.machine_id);
    let outcome = ctx
        .federation
        .push_queue_job(qref.machine.as_deref(), &qref.queue, input, true)
        .await
        .map_err(|e| ActionError::Fatal(format!("queue push to '{raw_target}' failed: {e}")))?;
    *fanout_count = fanout_count.saturating_add(1);
    if is_local && !outcome.spooled_offline {
        ctx.queue_notify.notify_waiters();
    }
    Ok(serde_json::to_value(outcome).unwrap_or_else(|_| json!({})))
}

async fn forward_remote_enqueues(
    ctx: &LoopRuntimeContext,
    loop_name: &str,
    lineage: &LoopLineage,
    fanout_count: &mut usize,
    intents: &[RemoteEnqueueIntent],
) -> Result<u64, ActionError> {
    let mut count = 0u64;
    for intent in intents {
        if *fanout_count >= MAX_LOOP_ACTION_FANOUT {
            return Err(ActionError::Fatal(format!(
                "queue loop fan-out limit exceeded (max {MAX_LOOP_ACTION_FANOUT} enqueues per execution on loop '{loop_name}')"
            )));
        }
        let next_lineage = lineage.advance(loop_name)?;
        let stamped_meta = next_lineage.stamp_metadata(json!({
            "rule_name": intent.rule_name,
            "agent_target": intent.agent_target,
            "bundle_id": intent.bundle_id,
        }));
        let input = WorkQueuePushInput {
            queue: intent.queue.clone(),
            lane: intent.lane.clone(),
            job_type: Some(intent.job_type.clone()),
            payload: intent.payload.clone(),
            priority: intent.priority,
            delay_ms: None,
            ttl_ms: None,
            max_attempts: None,
            idempotency_key: intent.idempotency_key.clone(),
            origin_machine_id: Some(ctx.machine_id.clone()),
            metadata: stamped_meta,
        };
        ctx.federation
            .push_queue_job(Some(&intent.machine), &intent.queue, input, true)
            .await
            .map_err(|e| {
                ActionError::Fatal(format!(
                    "remote enqueue to '{}:{}' failed: {e}",
                    intent.machine, intent.queue
                ))
            })?;
        *fanout_count = fanout_count.saturating_add(1);
        count += 1;
    }
    Ok(count)
}

fn extract_adapter_vars(vars_val: Option<&Value>, payload: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = vars_val.and_then(|v| v.as_object()) else {
        return out;
    };
    for (k, v) in obj {
        let rendered = match v {
            Value::String(s) => render_string_template(s, payload).unwrap_or_else(|_| s.clone()),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        out.insert(k.clone(), rendered);
    }
    out
}

/// Executes any configured `LoopActionConfig` against `payload`.
/// Supports `"route"`, `"queue_push"`, `"adapter_invoke"`, `"agent"` (live PTY, remote seat,
/// or headless harness via `run_adapter_turn`), `"agent_message"`, `"bundle_run"`, and `"noop"`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_loop_action(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    payload: Value,
    default_idempotency_key: Option<&str>,
    msg_notify: Option<&Arc<Notify>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<ActionExecutionOutcome, ActionError> {
    execute_loop_action_with_lineage(
        ctx,
        cfg,
        payload,
        default_idempotency_key,
        msg_notify,
        shutdown_rx,
        &LoopLineage::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_loop_action_with_lineage(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    payload: Value,
    default_idempotency_key: Option<&str>,
    msg_notify: Option<&Arc<Notify>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    lineage: &LoopLineage,
) -> Result<ActionExecutionOutcome, ActionError> {
    let action = &cfg.action;
    let is_adapter_owned = cfg
        .owner_seat_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let msg_from_seat = if is_adapter_owned {
        cfg.owner_seat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("loop:{}", cfg.name))
    } else {
        format!("loop:{}", cfg.name)
    };
    let mut fanout_count = 0usize;
    let payload = if let Some(ref spec) = action.transform {
        apply_transform(spec, &payload)
            .map_err(|e| ActionError::Fatal(format!("action.transform failed: {e}")))?
    } else {
        payload
    };
    let kind = resolve_action_kind(action);
    let default_action_lane = action
        .extra
        .get("target_lane")
        .or_else(|| action.extra.get("lane"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    match kind.as_str() {
        "noop" => Ok(ActionExecutionOutcome {
            result: json!({ "action": "noop" }),
            items_out: 0,
            jobs_enqueued: 0,
        }),

        "route" => {
            if action.routes.is_empty() {
                return Ok(ActionExecutionOutcome {
                    result: json!({ "action": "route", "matched": 0 }),
                    items_out: 0,
                    jobs_enqueued: 0,
                });
            }
            let matches = evaluate_routes(&action.routes, action.route_match_mode, &payload)
                .map_err(|e| ActionError::Fatal(format!("route evaluation failed: {e}")))?;

            let mut jobs_enqueued = 0u64;
            let mut items_out = 0u64;
            let mut dropped = 0u64;
            let mut match_summaries = Vec::with_capacity(matches.len());

            for m in matches {
                if m.drop {
                    dropped += 1;
                    match_summaries.push(json!({ "rule": m.rule_name, "dropped": true }));
                    continue;
                }
                items_out += 1;
                let idem = m.idempotency_key.clone().or_else(|| {
                    default_idempotency_key.map(|k| format!("{k}:{}", m.rule_name))
                });

                if let Some(ref tq) = m.target_queue {
                    let full_ref = match tq.machine {
                        Some(ref mach) => format!("{mach}:{}", tq.queue),
                        None => tq.queue.clone(),
                    };
                    let pushed = push_target_queue_ref(
                        ctx,
                        &cfg.name,
                        lineage,
                        &mut fanout_count,
                        &full_ref,
                        m.target_lane.clone().or_else(|| default_action_lane.clone()),
                        m.job_type.clone().or_else(|| action.job_type.clone()),
                        m.payload.clone(),
                        m.priority.or(action.priority),
                        idem.clone(),
                        json!({ "loop": cfg.name, "route": m.rule_name }),
                    )
                    .await?;
                    jobs_enqueued += 1;
                    match_summaries.push(json!({
                        "rule": m.rule_name,
                        "target_queue": full_ref,
                        "pushed": pushed,
                    }));
                } else if let Some(ref adapter_name) = m.adapter {
                    let req = AdapterInvokeRequest {
                        adapter_name: adapter_name.clone(),
                        body: Some(m.payload.clone()),
                        ..Default::default()
                    };
                    let res = invoke_api_adapter(ctx.store.clone(), req)
                        .await
                        .map_err(ActionError::Fatal)?;
                    let remote_n = forward_remote_enqueues(
                        ctx,
                        &cfg.name,
                        lineage,
                        &mut fanout_count,
                        &res.remote_enqueues,
                    )
                    .await?;
                    if res.enqueued_count > 0 {
                        ctx.queue_notify.notify_waiters();
                    }
                    jobs_enqueued += (res.enqueued_count as u64) + remote_n;
                    match_summaries.push(json!({
                        "rule": m.rule_name,
                        "adapter": adapter_name,
                        "status_code": res.status_code,
                        "ok": res.ok,
                    }));
                } else if let Some(ref target) = m.agent_target {
                    let text = serde_json::to_string(&m.payload).unwrap_or_default();
                    let enq_in = AgentMessageEnqueueInput {
                        from_seat: msg_from_seat.clone(),
                        to_machine: action.agent_machine.clone(),
                        to_target: target.clone(),
                        deliver_when_idle: action.deliver_when_idle,
                        wake_agent: action.wake_agent,
                        idempotency_key: idem,
                        text,
                        payload: m.payload.clone(),
                        ..Default::default()
                    };
                    let msg_res =
                        dispatch_agent_message(ctx, &enq_in, is_adapter_owned, msg_notify).await?;
                    match_summaries.push(json!({
                        "rule": m.rule_name,
                        "agent_target": target,
                        "message": msg_res,
                    }));
                } else if let Some(ref bid) = m.bundle_id {
                    let started = start_bundle_action(
                        ctx,
                        bid,
                        action.bundle_version.as_deref(),
                        &m.payload,
                        action.extra.get("harness_override").and_then(|v| v.as_str()),
                    )?;
                    match_summaries.push(json!({
                        "rule": m.rule_name,
                        "bundle_id": bid,
                        "started": started,
                    }));
                }
            }

            Ok(ActionExecutionOutcome {
                result: json!({
                    "action": "route",
                    "matched": items_out,
                    "dropped": dropped,
                    "jobs_enqueued": jobs_enqueued,
                    "routes": match_summaries,
                }),
                items_out,
                jobs_enqueued,
            })
        }

        "queue_push" | "queue" => {
            let target_queue = action
                .target_queue
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ActionError::Fatal("queue_push action requires target_queue".into()))?;
            let idem = render_optional_idempotency(
                action.idempotency_template.as_deref(),
                &payload,
                default_idempotency_key,
            )?;
            let pushed = push_target_queue_ref(
                ctx,
                &cfg.name,
                lineage,
                &mut fanout_count,
                target_queue,
                default_action_lane.clone(),
                action.job_type.clone(),
                payload,
                action.priority,
                idem,
                json!({ "loop": cfg.name }),
            )
            .await?;
            Ok(ActionExecutionOutcome {
                result: json!({ "action": "queue_push", "pushed": pushed }),
                items_out: 1,
                jobs_enqueued: 1,
            })
        }

        "adapter_invoke" | "adapter" => {
            let adapter_name = action
                .adapter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ActionError::Fatal("adapter_invoke action requires action.adapter".into())
                })?;
            let vars = extract_adapter_vars(action.extra.get("vars"), &payload);
            let skip_enqueue = action
                .extra
                .get("skip_enqueue")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let use_cursor = action
                .extra
                .get("use_cursor")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cursor_scope = action
                .extra
                .get("cursor_scope")
                .and_then(|v| v.as_str())
                .map(String::from);

            let req = AdapterInvokeRequest {
                adapter_name: adapter_name.to_string(),
                vars,
                body: Some(payload),
                skip_enqueue,
                use_cursor,
                cursor_scope,
                ..Default::default()
            };
            let res = invoke_api_adapter(ctx.store.clone(), req)
                .await
                .map_err(ActionError::Fatal)?;
            let mut jobs_enqueued = res.enqueued_count as u64;
            if res.enqueued_count > 0 {
                ctx.queue_notify.notify_waiters();
            }
            jobs_enqueued += forward_remote_enqueues(
                ctx,
                &cfg.name,
                lineage,
                &mut fanout_count,
                &res.remote_enqueues,
            )
            .await?;

            let output_queue = action
                .extra
                .get("output_queue")
                .and_then(|v| v.as_str())
                .or(action.target_queue.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut output_push = None;
            if let Some(oq) = output_queue {
                let idem = render_optional_idempotency(
                    action.idempotency_template.as_deref(),
                    &res.data,
                    default_idempotency_key,
                )?;
                let pushed = push_target_queue_ref(
                    ctx,
                    &cfg.name,
                    lineage,
                    &mut fanout_count,
                    oq,
                    default_action_lane.clone(),
                    action.job_type.clone().or_else(|| Some("adapter.output".into())),
                    res.data.clone(),
                    action.priority,
                    idem,
                    json!({ "loop": cfg.name, "adapter": adapter_name, "status_code": res.status_code }),
                )
                .await?;
                jobs_enqueued += 1;
                output_push = Some(pushed);
            }

            if !res.ok {
                return Err(ActionError::Fatal(format!(
                    "adapter '{adapter_name}' returned non-2xx HTTP status {}",
                    res.status_code
                )));
            }

            Ok(ActionExecutionOutcome {
                result: json!({
                    "action": "adapter_invoke",
                    "adapter": adapter_name,
                    "status_code": res.status_code,
                    "ok": res.ok,
                    "enqueued_count": res.enqueued_count,
                    "output_push": output_push,
                }),
                items_out: 1,
                jobs_enqueued,
            })
        }

        "agent" | "headless_agent" | "pty" => {
            let prompt = render_prompt_text(action, &payload)?;

            // Headless harness execution mode (mock / opencode / codex / claude / agy / grok)
            if let Some(harness) = action
                .extra
                .get("harness")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return execute_headless_agent_action(
                    ctx,
                    cfg,
                    harness,
                    prompt,
                    payload,
                    default_idempotency_key,
                    lineage,
                )
                .await;
            }

            let target = action
                .agent_target
                .as_deref()
                .or_else(|| action.extra.get("seat_id").and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ActionError::Fatal(
                        "agent action requires action.agent_target, extra.seat_id, or extra.harness"
                            .into(),
                    )
                })?;

            // Remote machine seat delivery
            if !is_local_machine(action.agent_machine.as_deref(), &ctx.machine_id) {
                let remote_machine = action.agent_machine.as_deref().unwrap_or("").trim();
                let res = ctx
                    .federation
                    .send_remote_agent_message(
                        remote_machine,
                        json!({
                            "from_seat": msg_from_seat,
                            "to_target": target,
                            "text": prompt,
                            "payload": payload,
                            "deliver_when_idle": action.deliver_when_idle,
                            "wake_agent": action.wake_agent,
                        }),
                    )
                    .await
                    .map_err(|e| ActionError::Retryable {
                        delay_ms: 5_000,
                        message: format!("remote agent message delivery failed: {e}"),
                    })?;
                return Ok(ActionExecutionOutcome {
                    result: json!({
                        "action": "agent_remote",
                        "machine": remote_machine,
                        "target": target,
                        "response": res,
                    }),
                    items_out: 1,
                    jobs_enqueued: 0,
                });
            }

            // Live local PTY seat injection with idle-grace gating and escape sanitization
            if !ctx.pty.is_alive(target) {
                return Err(ActionError::Retryable {
                    delay_ms: 3_000,
                    message: format!("target PTY seat '{target}' is not alive"),
                });
            }
            let idle_grace_ms = action
                .extra
                .get("idle_grace_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_IDLE_GRACE_MS);
            let idle_wait_ms = action
                .extra
                .get("idle_wait_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(30_000);

            if action.deliver_when_idle || cfg.idle_only {
                let deadline = Instant::now() + Duration::from_millis(idle_wait_ms);
                while !is_seat_idle(&ctx.pty, target, idle_grace_ms) {
                    if Instant::now() >= deadline {
                        return Err(ActionError::Retryable {
                            delay_ms: 2_000,
                            message: format!("target PTY seat '{target}' is busy"),
                        });
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                return Err(ActionError::Retryable {
                                    delay_ms: 0,
                                    message: "shutting down while waiting for idle PTY".into(),
                                });
                            }
                        }
                    }
                }
            }

            let sanitized = sanitize_prompt_for_pty(&prompt);
            let delivered_bytes = deliver_sanitized_to_pty(&ctx.pty, target, &sanitized)
                .await
                .map_err(|e| ActionError::Retryable {
                    delay_ms: 2_000,
                    message: format!("PTY delivery to '{target}' failed: {e}"),
                })?;

            Ok(ActionExecutionOutcome {
                result: json!({
                    "action": "agent_pty",
                    "seat_id": target,
                    "delivered": true,
                    "bytes": delivered_bytes,
                }),
                items_out: 1,
                jobs_enqueued: 0,
            })
        }

        "agent_message" | "message" => {
            // Also support headless harness if configured on agent_message
            if let Some(harness) = action
                .extra
                .get("harness")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let prompt = render_prompt_text(action, &payload)?;
                return execute_headless_agent_action(
                    ctx,
                    cfg,
                    harness,
                    prompt,
                    payload,
                    default_idempotency_key,
                    lineage,
                )
                .await;
            }

            let target = if is_adapter_owned {
                if payload
                    .get("to_target")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Err(ActionError::Fatal(
                        "FORBIDDEN_SCOPE: adapter-owned loop cannot override agent_message target via payload.to_target"
                            .into(),
                    ));
                }
                action
                    .agent_target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ActionError::Fatal(
                            "FORBIDDEN_SCOPE: adapter-owned agent_message loop requires static action.agent_target"
                                .into(),
                        )
                    })?
            } else {
                action
                    .agent_target
                    .as_deref()
                    .or_else(|| payload.get("to_target").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ActionError::Fatal("agent_message action requires action.agent_target".into())
                    })?
            };
            let text = render_prompt_text(action, &payload)?;
            let idem = render_optional_idempotency(
                action.idempotency_template.as_deref(),
                &payload,
                default_idempotency_key,
            )?;
            let enq_in = AgentMessageEnqueueInput {
                from_seat: msg_from_seat,
                to_machine: action.agent_machine.clone(),
                to_target: target.to_string(),
                priority: action.priority,
                deliver_when_idle: action.deliver_when_idle,
                wake_agent: action.wake_agent,
                idempotency_key: idem,
                text,
                payload,
                ..Default::default()
            };
            let res = dispatch_agent_message(ctx, &enq_in, is_adapter_owned, msg_notify).await?;
            Ok(ActionExecutionOutcome {
                result: json!({ "action": "agent_message", "message": res }),
                items_out: 1,
                jobs_enqueued: 0,
            })
        }

        "bundle_run" | "bundle" | "start_bundle" => {
            let bundle_id = action
                .bundle_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ActionError::Fatal("bundle_run action requires bundle_id".into()))?;
            let started = start_bundle_action(
                ctx,
                bundle_id,
                action.bundle_version.as_deref(),
                &payload,
                action.extra.get("harness_override").and_then(|v| v.as_str()),
            )?;
            Ok(ActionExecutionOutcome {
                result: json!({ "action": "bundle_run", "started": started }),
                items_out: 1,
                jobs_enqueued: 0,
            })
        }

        other => Err(ActionError::Fatal(format!(
            "unsupported loop action kind '{other}'"
        ))),
    }
}

async fn execute_headless_agent_action(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    harness: &str,
    prompt: String,
    input_payload: Value,
    default_idempotency_key: Option<&str>,
    lineage: &LoopLineage,
) -> Result<ActionExecutionOutcome, ActionError> {
    let action = &cfg.action;
    let model = action
        .extra
        .get("model")
        .and_then(|v| v.as_str())
        .map(String::from);
    let reasoning_effort = action
        .extra
        .get("reasoning_effort")
        .and_then(|v| v.as_str())
        .map(String::from);
    let cwd = action
        .extra
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.data_dir.clone());
    let timeout_ms = action
        .extra
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_HEADLESS_AGENT_TIMEOUT_MS)
        .clamp(1_000, 900_000);

    let resolved = {
        let st = ctx.store.lock().unwrap();
        st.resolve_harness(harness)
            .unwrap_or_else(|_| resolve_harness_profile(harness, &[], &[]))
    };

    let turn_uid = Uuid::now_v7().simple().to_string();
    let artifacts_dir = ctx
        .data_dir
        .join("loop_artifacts")
        .join(&cfg.name)
        .join(&turn_uid);
    let mut extra_env = HashMap::new();
    // Prevent trace feedback loops from automation-triggered headless turns
    extra_env.insert("LATTICE_TRACE_SKIP".to_string(), "1".to_string());

    let inv = AdapterInvocation {
        run_id: format!("loop_{}", cfg.loop_id),
        step_id: cfg.name.clone(),
        role: "automation".to_string(),
        seat_id: format!("loop:{}:{}", cfg.name, turn_uid),
        instance_id: format!("inst_{turn_uid}"),
        harness: harness.to_string(),
        model,
        reasoning_effort,
        prompt,
        cwd,
        artifacts_dir,
        workspace_mode: "read_only".to_string(),
        resume_session_id: None,
        previous_cumulative_tokens: None,
        attempt_index: 1,
        extra_env,
        is_orchestrator: false,
        activity: None,
        resolved_harness: Some(resolved),
        sandbox: None,
    };

    let turn = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        run_adapter_turn(&inv, &ctx.pty),
    )
    .await
    .map_err(|_| {
        ActionError::Fatal(format!(
            "headless agent harness '{harness}' timed out after {timeout_ms}ms"
        ))
    })?
    .map_err(|e| ActionError::Fatal(format!("headless agent '{harness}' failed: {e}")))?;

    let outcome_str = match &turn.outcome {
        AdapterOutcome::Passed => "passed",
        AdapterOutcome::Rejected { .. } => "rejected",
        AdapterOutcome::ClarificationNeeded { .. } => "clarification_needed",
        AdapterOutcome::Failed { .. } => "failed",
    };

    if let AdapterOutcome::Failed { reason } = &turn.outcome {
        return Err(ActionError::Fatal(format!(
            "headless agent '{harness}' reported failure: {reason}"
        )));
    }

    let output_payload = json!({
        "loop": cfg.name,
        "harness": harness,
        "outcome": outcome_str,
        "assistant_text": turn.assistant_text,
        "latency_ms": turn.metrics.latency_ms,
        "input_tokens": turn.metrics.input_tokens,
        "output_tokens": turn.metrics.output_tokens,
        "cost_usd": turn.metrics.cost_usd,
        "input": input_payload,
    });

    let mut jobs_enqueued = 0u64;
    let mut output_push = None;
    let output_queue = action
        .extra
        .get("output_queue")
        .and_then(|v| v.as_str())
        .or(action.target_queue.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(oq) = output_queue {
        let idem = render_optional_idempotency(
            action.idempotency_template.as_deref(),
            &output_payload,
            default_idempotency_key,
        )?;
        let default_action_lane = action
            .extra
            .get("target_lane")
            .or_else(|| action.extra.get("lane"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut fanout_count = 0usize;
        let pushed = push_target_queue_ref(
            ctx,
            &cfg.name,
            lineage,
            &mut fanout_count,
            oq,
            default_action_lane,
            action
                .job_type
                .clone()
                .or_else(|| Some("agent.output".to_string())),
            output_payload.clone(),
            action.priority,
            idem,
            json!({ "loop": cfg.name, "harness": harness }),
        )
        .await?;
        jobs_enqueued += 1;
        output_push = Some(pushed);
    }

    Ok(ActionExecutionOutcome {
        result: json!({
            "action": "headless_agent",
            "harness": harness,
            "outcome": outcome_str,
            "assistant_text": redact_log_text(&turn.assistant_text, 1024),
            "output_push": output_push,
        }),
        items_out: 1,
        jobs_enqueued,
    })
}

async fn dispatch_agent_message(
    ctx: &LoopRuntimeContext,
    input: &AgentMessageEnqueueInput,
    enforce_limit: bool,
    msg_notify: Option<&Arc<Notify>>,
) -> Result<Value, ActionError> {
    if !is_local_machine(input.to_machine.as_deref(), &ctx.machine_id) {
        let remote = input.to_machine.as_deref().unwrap_or("").trim();
        let payload = serde_json::to_value(input)
            .map_err(|e| ActionError::Fatal(format!("failed to serialize agent message: {e}")))?;
        let res = ctx
            .federation
            .send_remote_agent_message(remote, payload)
            .await
            .map_err(|e| ActionError::Retryable {
                delay_ms: 5_000,
                message: format!("remote agent message send to '{remote}' failed: {e}"),
            })?;
        return Ok(res);
    }

    let (msg, deduplicated) = {
        let mut st = ctx.store.lock().unwrap();
        st.enqueue_agent_message(input, enforce_limit)
            .map_err(|e| ActionError::Fatal(format!("enqueue_agent_message failed: {e}")))?
    };
    if let Some(n) = msg_notify {
        n.notify_waiters();
    }
    Ok(json!({
        "msg_id": msg.msg_id,
        "status": msg.status,
        "deduplicated": deduplicated,
    }))
}

fn start_bundle_action(
    ctx: &LoopRuntimeContext,
    bundle_id: &str,
    bundle_version: Option<&str>,
    inputs: &Value,
    harness_override: Option<&str>,
) -> Result<Value, ActionError> {
    let (run_id, pinned_ver) = {
        let mut st = ctx.store.lock().unwrap();
        st.start_bundle_run(bundle_id, bundle_version, inputs, None, None)
            .map_err(|e| ActionError::Fatal(format!("start_bundle_run '{bundle_id}' failed: {e}")))?
    };

    let spawned = if let Some(ref engine) = ctx.engine {
        let eng = engine.clone();
        let rid = run_id.clone();
        let ho = harness_override.map(String::from);
        tokio::spawn(async move {
            let _ = eng.execute_run(&rid, ho).await;
        });
        true
    } else {
        false
    };

    Ok(json!({
        "run_id": run_id,
        "bundle_id": bundle_id,
        "bundle_version": pinned_ver,
        "execution_spawned": spawned,
    }))
}

// ── 6. Loop Stats & Run Log Helpers ───────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn record_loop_outcome(
    store: &Arc<Mutex<Storage>>,
    loop_name: &str,
    started_at: String,
    started_at_ms: i64,
    outcome: &str,
    items_in: u64,
    items_out: u64,
    jobs_enqueued: u64,
    jobs_acked: u64,
    jobs_nacked: u64,
    error: Option<String>,
    summary: Option<String>,
    count_iteration: bool,
) {
    let ended_at = now_rfc3339();
    let now_ms = now_epoch_ms();
    let duration_ms = u64::try_from(now_ms.saturating_sub(started_at_ms).max(0)).unwrap_or(0);
    let safe_err = error.as_deref().map(|e| redact_log_text(e, 2048));
    let safe_summary = summary.as_deref().map(|s| redact_log_text(s, 1024));

    let mut st = store.lock().unwrap();
    let Ok(mut cfg) = st.get_native_loop(loop_name) else {
        return;
    };

    let is_error = matches!(outcome, "error" | "lease_lost");
    if count_iteration {
        cfg.iterations = cfg.iterations.saturating_add(1);
    }
    cfg.total_runs = cfg.total_runs.saturating_add(1);
    cfg.last_run_at = Some(ended_at.clone());
    if is_error {
        cfg.total_errors = cfg.total_errors.saturating_add(1);
        cfg.consecutive_errors = cfg.consecutive_errors.saturating_add(1);
        cfg.last_error = safe_err.clone();
        let shift = cfg.consecutive_errors.saturating_sub(1).min(8);
        let backoff = cfg
            .backoff_base_ms
            .saturating_mul(1u64 << shift)
            .min(cfg.backoff_max_ms);
        cfg.backoff_until_ms = Some(now_ms.saturating_add(i64::try_from(backoff).unwrap_or(i64::MAX)));
        if cfg.consecutive_errors >= cfg.circuit_breaker_threshold {
            cfg.circuit_open = true;
        }
    } else {
        cfg.total_successes = cfg.total_successes.saturating_add(1);
        cfg.consecutive_errors = 0;
        cfg.circuit_open = false;
        cfg.backoff_until_ms = None;
        cfg.last_success_at = Some(ended_at.clone());
    }

    if let Some(max_it) = cfg.max_iterations
        && cfg.iterations >= max_it
    {
        cfg.enabled = false;
    }
    cfg.updated_at = ended_at.clone();

    let log = NativeLoopRunLog {
        run_id: format!("lpr_{}", Uuid::now_v7().simple()),
        loop_name: cfg.name.clone(),
        loop_id: cfg.loop_id.clone(),
        kind: cfg.kind.clone(),
        origin_machine_id: cfg.origin_machine_id.clone(),
        started_at,
        started_at_ms,
        ended_at,
        duration_ms,
        outcome: outcome.to_string(),
        items_in,
        items_out,
        jobs_enqueued,
        jobs_acked,
        jobs_nacked,
        error: safe_err,
        summary: safe_summary,
    };
    let _ = st.record_loop_run_log(&log);
    let _ = st.save_native_loop(&cfg);
}

fn check_loop_runnable(cfg: &NativeLoopConfig) -> bool {
    if !cfg.enabled || cfg.paused || cfg.circuit_open {
        return false;
    }
    if let Some(max_it) = cfg.max_iterations
        && cfg.iterations >= max_it
    {
        return false;
    }
    if let Some(exp) = cfg.expires_at_ms
        && now_epoch_ms() >= exp
    {
        return false;
    }
    true
}

// ── 7. Queue Consumer Job Execution (with Auto Lease Heartbeat) ───────────────

enum JobProcessOutcome {
    FilteredOut,
    Completed(ActionExecutionOutcome),
}

fn resolve_queue_consumer_sources(cfg: &NativeLoopConfig) -> Result<Vec<(Option<String>, String)>, String> {
    if let Some(arr) = cfg.source.extra.get("sources").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                let qref = parse_machine_queue_ref(s)?;
                out.push((qref.machine, qref.queue));
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }

    let raw_queue = cfg
        .source
        .queue
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("queue_consumer loop '{}' requires source.queue", cfg.name))?;

    let explicit_machine = cfg
        .source
        .extra
        .get("source_machine")
        .or_else(|| cfg.source.extra.get("machine"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    if explicit_machine.is_some() {
        Ok(vec![(explicit_machine, raw_queue.to_string())])
    } else {
        let qref = parse_machine_queue_ref(raw_queue)?;
        Ok(vec![(qref.machine, qref.queue)])
    }
}

fn resolve_queue_consumer_lanes(cfg: &NativeLoopConfig) -> (Vec<String>, Option<String>) {
    let mut lanes = Vec::new();
    if let Some(arr) = cfg.source.extra.get("lanes").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                for part in s.split(',') {
                    let t = part.trim();
                    if !t.is_empty() && !lanes.iter().any(|x| x == t) {
                        lanes.push(t.to_string());
                    }
                }
            }
        }
    } else if let Some(single) = cfg.source.extra.get("lane").and_then(|v| v.as_str()) {
        for part in single.split(',') {
            let t = part.trim();
            if !t.is_empty() && !lanes.iter().any(|x| x == t) {
                lanes.push(t.to_string());
            }
        }
    }
    let strategy = cfg
        .source
        .extra
        .get("lane_strategy")
        .or_else(|| cfg.source.extra.get("strategy"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    (lanes, strategy)
}

async fn process_single_queue_job(
    ctx: LoopRuntimeContext,
    cfg: NativeLoopConfig,
    source_machine: Option<String>,
    job: WorkQueueJob,
    worker_id: String,
    lease_ms: u64,
    msg_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Value {
    let started_at = now_rfc3339();
    let started_at_ms = now_epoch_ms();

    let hb_interval_ms = cfg
        .source
        .extra
        .get("heartbeat_interval_ms")
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(100, 300_000))
        .unwrap_or_else(|| (lease_ms / 2).max(1_000));

    let (hb_stop_tx, mut hb_stop_rx) = watch::channel(false);
    let (lease_lost_tx, mut lease_lost_rx) = oneshot::channel::<String>();

    // Spawn automatic background lease heartbeat task!
    let hb_fed = ctx.federation.clone();
    let hb_machine = source_machine.clone();
    let hb_queue = job.queue.clone();
    let hb_job_id = job.job_id.clone();
    let hb_worker = worker_id.clone();
    let mut hb_shutdown = shutdown_rx.clone();
    let hb_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(hb_interval_ms));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick so first heartbeat fires after hb_interval_ms
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = hb_fed
                        .heartbeat_job(
                            hb_machine.as_deref(),
                            &hb_queue,
                            &hb_job_id,
                            &hb_worker,
                            lease_ms,
                        )
                        .await
                    {
                        let _ = lease_lost_tx.send(err);
                        break;
                    }
                }
                res = hb_stop_rx.changed() => {
                    if res.is_err() || *hb_stop_rx.borrow() {
                        break;
                    }
                }
                res = hb_shutdown.changed() => {
                    if res.is_err() || *hb_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Optional test/diagnostic artificial processing delay (strictly bounded)
    let test_delay_ms = cfg
        .source
        .extra
        .get("test_handler_delay_ms")
        .and_then(|v| v.as_u64())
        .map(|v| v.min(10_000))
        .unwrap_or(0);

    let mut action_shutdown = shutdown_rx.clone();
    let work_fut = async {
        if test_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(test_delay_ms)).await;
        }
        // 1. Optional loop-level declarative filter
        if let Some(ref filter) = cfg.source.filter {
            let matched = eval_filter(filter, &job.payload)
                .map_err(|e| ActionError::Fatal(format!("filter evaluation failed: {e}")))?;
            if !matched {
                return Ok(JobProcessOutcome::FilteredOut);
            }
        }
        // 2. Optional loop-level declarative transform
        let transformed = if let Some(ref transform) = cfg.source.transform {
            apply_transform(transform, &job.payload)
                .map_err(|e| ActionError::Fatal(format!("transform evaluation failed: {e}")))?
        } else {
            job.payload.clone()
        };
        // 3. Execute action (or conditional routes) with queue loop amplification lineage
        let lineage = LoopLineage::from_job_metadata(&job.metadata);
        let outcome = execute_loop_action_with_lineage(
            &ctx,
            &cfg,
            transformed,
            Some(&format!("job:{}", job.job_id)),
            Some(&msg_notify),
            &mut action_shutdown,
            &lineage,
        )
        .await?;
        Ok(JobProcessOutcome::Completed(outcome))
    };

    tokio::pin!(work_fut);

    enum SelectOutcome {
        Finished(Result<JobProcessOutcome, ActionError>),
        LeaseLost(String),
        ShuttingDown,
    }

    let sel = tokio::select! {
        res = &mut work_fut => SelectOutcome::Finished(res),
        Ok(reason) = &mut lease_lost_rx => SelectOutcome::LeaseLost(reason),
        res = shutdown_rx.changed() => {
            if res.is_err() || *shutdown_rx.borrow() {
                SelectOutcome::ShuttingDown
            } else {
                match work_fut.await {
                    res => SelectOutcome::Finished(res),
                }
            }
        }
    };

    let _ = hb_stop_tx.send(true);
    let _ = hb_handle.await;

    match sel {
        SelectOutcome::ShuttingDown => {
            // Immediately requeue with zero retry delay so shutdown never strands jobs
            let _ = ctx
                .federation
                .nack_job(
                    source_machine.as_deref(),
                    &job.queue,
                    &job.job_id,
                    &worker_id,
                    Some("daemon shutting down; requeuing in-flight job"),
                    Some(0),
                    false,
                )
                .await;
            record_loop_outcome(
                &ctx.store,
                &cfg.name,
                started_at,
                started_at_ms,
                "cancelled",
                1,
                0,
                0,
                0,
                1,
                None,
                Some(format!("requeued job {} on shutdown", job.job_id)),
                false,
            );
            json!({ "job_id": job.job_id, "status": "requeued_on_shutdown" })
        }

        SelectOutcome::LeaseLost(reason) => {
            // Lease lost/expired -> DO NOT ACK!
            record_loop_outcome(
                &ctx.store,
                &cfg.name,
                started_at,
                started_at_ms,
                "lease_lost",
                1,
                0,
                0,
                0,
                0,
                Some(format!("lease heartbeat failed for {}: {reason}", job.job_id)),
                None,
                true,
            );
            json!({ "job_id": job.job_id, "status": "lease_lost", "error": reason })
        }

        SelectOutcome::Finished(Ok(JobProcessOutcome::FilteredOut)) => {
            let ack_val = json!({ "filtered_out": true });
            let _ = ctx
                .federation
                .ack_job(
                    source_machine.as_deref(),
                    &job.queue,
                    &job.job_id,
                    &worker_id,
                    Some(ack_val.clone()),
                )
                .await;
            record_loop_outcome(
                &ctx.store,
                &cfg.name,
                started_at,
                started_at_ms,
                "filtered_out",
                1,
                0,
                0,
                1,
                0,
                None,
                Some(format!("filtered out job {}", job.job_id)),
                true,
            );
            json!({ "job_id": job.job_id, "status": "filtered_out" })
        }

        SelectOutcome::Finished(Ok(JobProcessOutcome::Completed(act))) => {
            let _ = ctx
                .federation
                .ack_job(
                    source_machine.as_deref(),
                    &job.queue,
                    &job.job_id,
                    &worker_id,
                    Some(act.result.clone()),
                )
                .await;
            record_loop_outcome(
                &ctx.store,
                &cfg.name,
                started_at,
                started_at_ms,
                "ok",
                1,
                act.items_out,
                act.jobs_enqueued,
                1,
                0,
                None,
                Some(format!("processed job {}", job.job_id)),
                true,
            );
            json!({
                "job_id": job.job_id,
                "status": "acked",
                "items_out": act.items_out,
                "jobs_enqueued": act.jobs_enqueued,
                "result": act.result,
            })
        }

        SelectOutcome::Finished(Err(err)) => {
            let retry_delay = match &err {
                ActionError::Retryable { delay_ms, .. } => Some(*delay_ms),
                ActionError::Fatal(_) => None,
            };
            let err_msg = redact_log_text(err.message(), 1024);
            let _ = ctx
                .federation
                .nack_job(
                    source_machine.as_deref(),
                    &job.queue,
                    &job.job_id,
                    &worker_id,
                    Some(&err_msg),
                    retry_delay,
                    false,
                )
                .await;
            let outcome_label = match err {
                ActionError::Retryable { .. } => "retry",
                ActionError::Fatal(_) => "error",
            };
            record_loop_outcome(
                &ctx.store,
                &cfg.name,
                started_at,
                started_at_ms,
                outcome_label,
                1,
                0,
                0,
                0,
                1,
                Some(err_msg.clone()),
                None,
                true,
            );
            json!({ "job_id": job.job_id, "status": "nacked", "error": err_msg })
        }
    }
}

// ── 8. Individual Supervised Loop Workers ─────────────────────────────────────

async fn run_queue_consumer_worker(
    ctx: LoopRuntimeContext,
    initial_cfg: NativeLoopConfig,
    msg_notify: Arc<Notify>,
    active_workers: Arc<AtomicUsize>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let concurrency = initial_cfg.max_concurrency.clamp(1, 16) as usize;
    let sem = Arc::new(Semaphore::new(concurrency));
    let rate_limiter = initial_cfg
        .rate_limit_per_min
        .map(|rpm| Arc::new(TokenBucket::new(rpm, initial_cfg.max_concurrency.clamp(1, 16))));
    let poll_interval = Duration::from_millis(
        initial_cfg
            .interval_ms
            .unwrap_or(1_000)
            .clamp(100, 30_000),
    );
    let lease_ms = initial_cfg
        .source
        .extra
        .get("lease_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_QUEUE_LEASE_MS)
        .clamp(2_000, 600_000);
    let batch_size = (initial_cfg.batch_size.clamp(1, 50) as usize).min(concurrency);

    let sources = match resolve_queue_consumer_sources(&initial_cfg) {
        Ok(s) => s,
        Err(e) => {
            let now = now_rfc3339();
            record_loop_outcome(
                &ctx.store,
                &initial_cfg.name,
                now,
                now_epoch_ms(),
                "error",
                0,
                0,
                0,
                0,
                0,
                Some(e),
                None,
                false,
            );
            return;
        }
    };

    let mut in_flight: JoinSet<()> = JoinSet::new();

    loop {
        // Reap finished job tasks without blocking
        while in_flight.try_join_next().is_some() {}

        if *stop_rx.borrow() {
            break;
        }

        // Reload fresh loop config for backoff/circuit/max_iterations checks
        let fresh_cfg = {
            let st = ctx.store.lock().unwrap();
            st.get_native_loop(&initial_cfg.name).ok()
        };
        let Some(cfg) = fresh_cfg else {
            break;
        };
        if !check_loop_runnable(&cfg) {
            break;
        }
        if let Some(until_ms) = cfg.backoff_until_ms {
            let now_ms = now_epoch_ms();
            if until_ms > now_ms {
                let wait = Duration::from_millis((until_ms - now_ms).min(5_000) as u64);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => continue,
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
            }
        }

        // Acquire at least 1 semaphore permit before pulling so we never over-lease jobs
        let first_permit = tokio::select! {
            p = sem.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        let mut permits = vec![first_permit];
        while permits.len() < batch_size {
            match sem.clone().try_acquire_owned() {
                Ok(p) => permits.push(p),
                Err(_) => break,
            }
        }

        if let Some(ref rl) = rate_limiter
            && !rl.acquire(&mut stop_rx).await
        {
            break;
        }

        let pull_limit = permits.len();
        // Unique per-pull worker_id ensures concurrent tasks of the same loop can NEVER
        // cross-heartbeat, cross-ack, or cross-nack each other's leases!
        let worker_id = format!(
            "loop:{}:{}:{}",
            cfg.name,
            ctx.machine_id,
            Uuid::now_v7().simple()
        );
        let (lanes, lane_strategy) = resolve_queue_consumer_lanes(&cfg);
        let (pulled, _statuses) = ctx
            .federation
            .pull_fan_in_with_lanes(
                &sources,
                pull_limit,
                &worker_id,
                lease_ms,
                5_000,
                (!lanes.is_empty()).then_some(lanes.as_slice()),
                lane_strategy.as_deref(),
            )
            .await;

        if pulled.is_empty() {
            drop(permits);
            tokio::select! {
                _ = ctx.queue_notify.notified() => {}
                _ = tokio::time::sleep(poll_interval) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
            }
            continue;
        }

        let mut permit_iter = permits.into_iter();
        for (src_machine, job) in pulled {
            let Some(permit) = permit_iter.next() else {
                // Defensive: immediately release any unexpected extra job
                let _ = ctx
                    .federation
                    .nack_job(
                        src_machine.as_deref(),
                        &job.queue,
                        &job.job_id,
                        &worker_id,
                        Some("concurrency permit unavailable"),
                        Some(0),
                        false,
                    )
                    .await;
                continue;
            };
            let ctx_c = ctx.clone();
            let cfg_c = cfg.clone();
            let wid_c = worker_id.clone();
            let msg_n = msg_notify.clone();
            let stop_c = stop_rx.clone();
            let aw = active_workers.clone();
            aw.fetch_add(1, Ordering::Relaxed);
            in_flight.spawn(async move {
                let _permit = permit;
                let _ = process_single_queue_job(
                    ctx_c,
                    cfg_c,
                    src_machine,
                    job,
                    wid_c,
                    lease_ms,
                    msg_n,
                    stop_c,
                )
                .await;
                aw.fetch_sub(1, Ordering::Relaxed);
            });
        }
        // Any unused permits drop here automatically
    }

    // Drain all in-flight jobs cleanly (they observe stop_rx and requeue cleanly)
    while in_flight.join_next().await.is_some() {}
}

async fn execute_adapter_poll_tick(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    dry_run: bool,
    msg_notify: Option<&Arc<Notify>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<Value, String> {
    let started_at = now_rfc3339();
    let started_at_ms = now_epoch_ms();
    let adapter_name = cfg
        .source
        .adapter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("adapter_poll loop '{}' requires source.adapter", cfg.name))?;

    let vars = extract_adapter_vars(cfg.source.adapter_vars.as_ref(), &json!({}));
    let cursor_scope = cfg
        .source
        .cursor_scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("loop:{}", cfg.name));

    let req = AdapterInvokeRequest {
        adapter_name: adapter_name.to_string(),
        vars,
        body: cfg.source.extra.get("body").cloned(),
        skip_enqueue: dry_run,
        use_cursor: !dry_run,
        cursor_scope: Some(cursor_scope),
        ..Default::default()
    };

    let res = match invoke_api_adapter(ctx.store.clone(), req).await {
        Ok(r) => r,
        Err(err) => {
            if !dry_run {
                record_loop_outcome(
                    &ctx.store,
                    &cfg.name,
                    started_at,
                    started_at_ms,
                    "error",
                    0,
                    0,
                    0,
                    0,
                    0,
                    Some(err.clone()),
                    None,
                    true,
                );
            }
            return Err(err);
        }
    };

    let mut remote_enqueued = 0u64;
    let mut action_enqueued = 0u64;
    if !dry_run {
        if res.enqueued_count > 0 {
            ctx.queue_notify.notify_waiters();
        }
        let mut remote_fanout = 0usize;
        let empty_lineage = LoopLineage::default();
        remote_enqueued = forward_remote_enqueues(
            ctx,
            &cfg.name,
            &empty_lineage,
            &mut remote_fanout,
            &res.remote_enqueues,
        )
        .await
        .map_err(|e| e.message().to_string())?;

        // If loop also defines a non-noop explicit action and response wasn't 304 Not Modified
        let action_kind = resolve_action_kind(&cfg.action);
        if res.ok && !res.not_modified && action_kind != "noop" {
            let mut payload = res.data.clone();
            let passes = match cfg.source.filter {
                Some(ref f) => eval_filter(f, &payload)?,
                None => true,
            };
            if passes {
                if let Some(ref ts) = cfg.source.transform {
                    payload = apply_transform(ts, &payload)?;
                }
                let act = execute_loop_action(ctx, cfg, payload, None, msg_notify, shutdown_rx)
                    .await
                    .map_err(|e| e.message().to_string())?;
                action_enqueued = act.jobs_enqueued;
            }
        }

        let total_enq = (res.enqueued_count as u64) + remote_enqueued + action_enqueued;
        let outcome = if res.ok { "ok" } else { "error" };
        let err_opt = (!res.ok).then(|| format!("adapter returned HTTP {}", res.status_code));
        record_loop_outcome(
            &ctx.store,
            &cfg.name,
            started_at,
            started_at_ms,
            outcome,
            res.pages_fetched as u64,
            total_enq,
            total_enq,
            0,
            0,
            err_opt,
            Some(format!(
                "adapter={} status={} pages={} enqueued={} remote={}",
                adapter_name, res.status_code, res.pages_fetched, res.enqueued_count, remote_enqueued
            )),
            true,
        );
    }

    Ok(json!({
        "loop": cfg.name,
        "kind": "adapter_poll",
        "dry_run": dry_run,
        "adapter": adapter_name,
        "status_code": res.status_code,
        "ok": res.ok,
        "pages_fetched": res.pages_fetched,
        "not_modified": res.not_modified,
        "enqueued_count": res.enqueued_count,
        "remote_enqueued": remote_enqueued,
        "action_enqueued": action_enqueued,
        "next_cursor": res.next_cursor,
    }))
}

async fn run_adapter_poll_worker(
    ctx: LoopRuntimeContext,
    initial_cfg: NativeLoopConfig,
    msg_notify: Arc<Notify>,
    active_workers: Arc<AtomicUsize>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let parsed_cron = initial_cfg
        .cron_expr
        .as_deref()
        .map(ParsedCron::parse)
        .transpose()
        .ok()
        .flatten();
    let interval = Duration::from_millis(
        initial_cfg
            .interval_ms
            .unwrap_or(DEFAULT_ADAPTER_POLL_INTERVAL_MS)
            .max(MIN_ADAPTER_POLL_INTERVAL_MS),
    );
    let rate_limiter = initial_cfg
        .rate_limit_per_min
        .map(|rpm| TokenBucket::new(rpm, 1));
    let mut last_fired_minute: Option<i64> = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let fresh_cfg = {
            let st = ctx.store.lock().unwrap();
            st.get_native_loop(&initial_cfg.name).ok()
        };
        let Some(cfg) = fresh_cfg else {
            break;
        };
        if !check_loop_runnable(&cfg) {
            break;
        }

        if let Some(ref cron) = parsed_cron {
            let now_s = now_epoch_secs();
            if !cron.should_fire_epoch_secs(now_s, &mut last_fired_minute) {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
            }
        }

        if let Some(until_ms) = cfg.backoff_until_ms {
            let now_ms = now_epoch_ms();
            if until_ms > now_ms {
                let wait = Duration::from_millis((until_ms - now_ms).min(10_000) as u64);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => continue,
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
            }
        }

        if let Some(ref rl) = rate_limiter
            && !rl.acquire(&mut stop_rx).await
        {
            break;
        }

        active_workers.fetch_add(1, Ordering::Relaxed);
        let _ = execute_adapter_poll_tick(&ctx, &cfg, false, Some(&msg_notify), &mut stop_rx).await;
        active_workers.fetch_sub(1, Ordering::Relaxed);

        if parsed_cron.is_some() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
            }
        } else {
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
    }
}

fn collect_watch_paths(cfg: &NativeLoopConfig) -> Vec<String> {
    if !cfg.source.watch_paths.is_empty() {
        return cfg.source.watch_paths.clone();
    }
    if let Some(single) = cfg
        .source
        .extra
        .get("watch_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return vec![single.to_string()];
    }
    Vec::new()
}

async fn emit_file_watch_events(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    events: &[FileWatchEvent],
    dry_run: bool,
    msg_notify: Option<&Arc<Notify>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(u64, u64, Vec<Value>), String> {
    let mut items_out = 0u64;
    let mut jobs_enqueued = 0u64;
    let mut emitted_preview = Vec::with_capacity(events.len());

    for ev in events {
        let mut payload = json!({
            "event": ev.kind,
            "path": ev.abs_path.display().to_string(),
            "rel_path": ev.rel_path,
            "watch_root": ev.watch_root.display().to_string(),
            "fingerprint": ev.fingerprint.as_display(),
            "size_bytes": ev.size_bytes,
            "mtime_ms": ev.mtime_ms,
            "loop": cfg.name,
        });
        let idem_key = format!(
            "fw:{}:{}:{}:{}",
            cfg.name,
            ev.rel_path,
            ev.kind,
            ev.fingerprint.as_key_part()
        );

        if let Some(ref filter) = cfg.source.filter
            && !eval_filter(filter, &payload)?
        {
            continue;
        }
        if let Some(ref ts) = cfg.source.transform {
            payload = apply_transform(ts, &payload)?;
        }

        if dry_run {
            items_out += 1;
            emitted_preview.push(json!({
                "event": ev.kind,
                "rel_path": ev.rel_path,
                "idempotency_key": idem_key,
                "payload": payload,
            }));
            continue;
        }

        let act = execute_loop_action(
            ctx,
            cfg,
            payload,
            Some(&idem_key),
            msg_notify,
            shutdown_rx,
        )
        .await
        .map_err(|e| e.message().to_string())?;
        items_out += act.items_out.max(1);
        jobs_enqueued += act.jobs_enqueued;
        emitted_preview.push(json!({
            "event": ev.kind,
            "rel_path": ev.rel_path,
            "idempotency_key": idem_key,
            "result": act.result,
        }));
    }
    Ok((items_out, jobs_enqueued, emitted_preview))
}

async fn run_file_watch_worker(
    ctx: LoopRuntimeContext,
    initial_cfg: NativeLoopConfig,
    msg_notify: Arc<Notify>,
    active_workers: Arc<AtomicUsize>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let interval = Duration::from_millis(
        initial_cfg
            .interval_ms
            .unwrap_or(DEFAULT_FILE_WATCH_INTERVAL_MS)
            .clamp(250, 300_000),
    );
    let emit_initial = initial_cfg
        .source
        .extra
        .get("emit_initial")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let rate_limiter = initial_cfg
        .rate_limit_per_min
        .map(|rpm| TokenBucket::new(rpm, 1));

    let mut baseline: Option<BTreeMap<String, FileSnapshotEntry>> = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let fresh_cfg = {
            let st = ctx.store.lock().unwrap();
            st.get_native_loop(&initial_cfg.name).ok()
        };
        let Some(cfg) = fresh_cfg else {
            break;
        };
        if !check_loop_runnable(&cfg) {
            break;
        }

        let paths = collect_watch_paths(&cfg);
        let globs = cfg.source.watch_globs.clone();
        let regex_opt = cfg
            .source
            .extra
            .get("regex")
            .and_then(|v| v.as_str())
            .map(String::from);
        let allowed_root = cfg
            .source
            .extra
            .get("_allowed_root")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let recursive = cfg.source.recursive;
        let data_dir = ctx.data_dir.clone();

        let started_at = now_rfc3339();
        let started_at_ms = now_epoch_ms();
        let scan_res = tokio::task::spawn_blocking(move || {
            scan_watch_paths_with_root_blocking(
                &paths,
                recursive,
                &globs,
                regex_opt.as_deref(),
                &data_dir,
                allowed_root.as_deref(),
            )
        })
        .await;

        let curr_snap = match scan_res {
            Ok(Ok(snap)) => snap,
            Ok(Err(e)) => {
                record_loop_outcome(
                    &ctx.store,
                    &cfg.name,
                    started_at,
                    started_at_ms,
                    "error",
                    0,
                    0,
                    0,
                    0,
                    0,
                    Some(e),
                    None,
                    true,
                );
                // Path jail / config error: wait before retrying
                tokio::select! {
                    _ = tokio::time::sleep(interval.max(Duration::from_secs(2))) => continue,
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
            }
            Err(e) => {
                record_loop_outcome(
                    &ctx.store,
                    &cfg.name,
                    started_at,
                    started_at_ms,
                    "error",
                    0,
                    0,
                    0,
                    0,
                    0,
                    Some(format!("file watcher join error: {e}")),
                    None,
                    true,
                );
                break;
            }
        };

        let events = match baseline {
            None => {
                let evs = if emit_initial {
                    diff_file_snapshots(&BTreeMap::new(), &curr_snap)
                } else {
                    Vec::new()
                };
                baseline = Some(curr_snap);
                evs
            }
            Some(ref prev) => {
                let evs = diff_file_snapshots(prev, &curr_snap);
                baseline = Some(curr_snap);
                evs
            }
        };

        if !events.is_empty() {
            if let Some(ref rl) = rate_limiter
                && !rl.acquire(&mut stop_rx).await
            {
                break;
            }
            active_workers.fetch_add(1, Ordering::Relaxed);
            match emit_file_watch_events(&ctx, &cfg, &events, false, Some(&msg_notify), &mut stop_rx)
                .await
            {
                Ok((items_out, jobs_enq, _)) => {
                    record_loop_outcome(
                        &ctx.store,
                        &cfg.name,
                        started_at,
                        started_at_ms,
                        "ok",
                        events.len() as u64,
                        items_out,
                        jobs_enq,
                        0,
                        0,
                        None,
                        Some(format!("detected {} file event(s)", events.len())),
                        true,
                    );
                }
                Err(err) => {
                    record_loop_outcome(
                        &ctx.store,
                        &cfg.name,
                        started_at,
                        started_at_ms,
                        "error",
                        events.len() as u64,
                        0,
                        0,
                        0,
                        0,
                        Some(err),
                        None,
                        true,
                    );
                }
            }
            active_workers.fetch_sub(1, Ordering::Relaxed);
        }

        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn execute_agent_watch_tick(
    ctx: &LoopRuntimeContext,
    cfg: &NativeLoopConfig,
    dry_run: bool,
) -> Result<Value, String> {
    let started_at = now_rfc3339();
    let started_at_ms = now_epoch_ms();
    let target = cfg
        .source
        .watch_target
        .as_deref()
        .or(cfg.action.agent_target.as_deref())
        .or(cfg.owner_seat_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("agent_watch loop '{}' requires watch_target or agent_target", cfg.name))?;

    let target_machine = cfg
        .action
        .agent_machine
        .as_deref()
        .or_else(|| {
            cfg.source
                .extra
                .get("target_machine")
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let idle_grace_ms = cfg
        .source
        .extra
        .get("idle_grace_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_IDLE_GRACE_MS);

    let max_ticks = cfg.max_iterations.or_else(|| {
        cfg.source
            .extra
            .get("max_ticks")
            .and_then(|v| v.as_u64())
    });
    if let Some(mt) = max_ticks
        && cfg.iterations >= mt
    {
        if !dry_run {
            let _ = ctx.store.lock().unwrap().set_native_loop_enabled(&cfg.name, false);
        }
        return Ok(json!({
            "loop": cfg.name,
            "kind": "agent_watch",
            "status": "max_ticks_reached",
            "iterations": cfg.iterations,
            "max_ticks": mt,
        }));
    }

    let next_tick = cfg.iterations.saturating_add(1);
    let tpl = cfg
        .action
        .message_template
        .as_deref()
        .or_else(|| cfg.source.extra.get("prompt").and_then(|v| v.as_str()))
        .unwrap_or("[lattice-watch {{loop}}] tick {{tick}}");
    let ctx_val = json!({
        "loop": cfg.name,
        "tick": next_tick,
        "target": target,
    });
    let rendered = render_string_template(tpl, &ctx_val)?;
    let sanitized = sanitize_prompt_for_pty(&rendered);

    if !is_local_machine(target_machine, &ctx.machine_id) {
        let remote = target_machine.unwrap_or("");
        if dry_run {
            return Ok(json!({
                "loop": cfg.name,
                "kind": "agent_watch",
                "dry_run": true,
                "remote_machine": remote,
                "target": target,
                "rendered_prompt": sanitized,
            }));
        }
        match ctx
            .federation
            .send_remote_agent_message(
                remote,
                json!({
                    "from_seat": format!("watch:{}", cfg.name),
                    "to_target": target,
                    "text": sanitized,
                    "deliver_when_idle": true,
                    "wake_agent": cfg.action.wake_agent,
                }),
            )
            .await
        {
            Ok(resp) => {
                record_loop_outcome(
                    &ctx.store,
                    &cfg.name,
                    started_at,
                    started_at_ms,
                    "ok",
                    1,
                    1,
                    0,
                    0,
                    0,
                    None,
                    Some(format!("nudged remote {remote}:{target} (tick {next_tick})")),
                    true,
                );
                if let Some(mt) = max_ticks
                    && next_tick >= mt
                {
                    let _ = ctx.store.lock().unwrap().set_native_loop_enabled(&cfg.name, false);
                }
                return Ok(json!({
                    "loop": cfg.name,
                    "kind": "agent_watch",
                    "delivered": true,
                    "remote_machine": remote,
                    "target": target,
                    "tick": next_tick,
                    "response": resp,
                }));
            }
            Err(e) => {
                record_loop_outcome(
                    &ctx.store,
                    &cfg.name,
                    started_at,
                    started_at_ms,
                    "error",
                    1,
                    0,
                    0,
                    0,
                    0,
                    Some(e.clone()),
                    None,
                    false,
                );
                return Err(e);
            }
        }
    }

    let alive = ctx.pty.is_alive(target);
    let idle = is_seat_idle(&ctx.pty, target, idle_grace_ms);
    if dry_run {
        return Ok(json!({
            "loop": cfg.name,
            "kind": "agent_watch",
            "dry_run": true,
            "target": target,
            "alive": alive,
            "idle": idle,
            "rendered_prompt": sanitized,
        }));
    }

    if !alive {
        return Ok(json!({
            "loop": cfg.name,
            "kind": "agent_watch",
            "delivered": false,
            "reason": "target_not_alive",
            "target": target,
        }));
    }
    if !idle {
        return Ok(json!({
            "loop": cfg.name,
            "kind": "agent_watch",
            "delivered": false,
            "reason": "target_busy",
            "target": target,
        }));
    }

    deliver_sanitized_to_pty(&ctx.pty, target, &sanitized)
        .await
        .map_err(|e| format!("agent_watch PTY delivery failed: {e}"))?;

    record_loop_outcome(
        &ctx.store,
        &cfg.name,
        started_at,
        started_at_ms,
        "ok",
        1,
        1,
        0,
        0,
        0,
        None,
        Some(format!("nudged local seat '{target}' (tick {next_tick})")),
        true,
    );
    if let Some(mt) = max_ticks
        && next_tick >= mt
    {
        let _ = ctx.store.lock().unwrap().set_native_loop_enabled(&cfg.name, false);
    }

    Ok(json!({
        "loop": cfg.name,
        "kind": "agent_watch",
        "delivered": true,
        "target": target,
        "tick": next_tick,
    }))
}

async fn run_agent_watch_worker(
    ctx: LoopRuntimeContext,
    initial_cfg: NativeLoopConfig,
    active_workers: Arc<AtomicUsize>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let parsed_cron = initial_cfg
        .cron_expr
        .as_deref()
        .map(ParsedCron::parse)
        .transpose()
        .ok()
        .flatten();
    let interval = Duration::from_millis(
        initial_cfg
            .interval_ms
            .unwrap_or(DEFAULT_AGENT_WATCH_INTERVAL_MS)
            .clamp(250, 86_400_000),
    );
    let rate_limiter = initial_cfg
        .rate_limit_per_min
        .map(|rpm| TokenBucket::new(rpm, 1));
    let mut last_fired_minute: Option<i64> = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let fresh_cfg = {
            let st = ctx.store.lock().unwrap();
            st.get_native_loop(&initial_cfg.name).ok()
        };
        let Some(cfg) = fresh_cfg else {
            break;
        };
        if !check_loop_runnable(&cfg) {
            break;
        }

        if let Some(ref cron) = parsed_cron {
            let now_s = now_epoch_secs();
            if !cron.should_fire_epoch_secs(now_s, &mut last_fired_minute) {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                }
            }
        }

        if let Some(ref rl) = rate_limiter
            && !rl.acquire(&mut stop_rx).await
        {
            break;
        }

        active_workers.fetch_add(1, Ordering::Relaxed);
        let _ = execute_agent_watch_tick(&ctx, &cfg, false).await;
        active_workers.fetch_sub(1, Ordering::Relaxed);

        let sleep_dur = if parsed_cron.is_some() {
            Duration::from_secs(1)
        } else {
            interval
        };
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
        }
    }
}

// ── 9. Background Services: Durable Message Delivery, Outbox Drain, Maintenance ─

fn resolve_adapter_seat_run_id(st: &Storage, seat_id: &str) -> Option<String> {
    let trimmed = seat_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seat) = st.get_seat(trimmed)
        && let Some(rid) = seat["run_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(rid.to_string());
    }
    if let Some(loop_name) = trimmed
        .strip_prefix("loop:")
        .or_else(|| trimmed.strip_prefix("watch:"))
        && let Ok(cfg) = st.get_native_loop(loop_name)
        && let Some(ref owner) = cfg.owner_seat_id
    {
        return resolve_adapter_seat_run_id(st, owner);
    }
    if let Some((prefix, _rest)) = trimmed.split_once(':')
        && prefix.starts_with("run_")
    {
        return Some(prefix.to_string());
    }
    None
}

fn is_cross_run_adapter_message(st: &Storage, from_seat: &str, to_target: &str) -> bool {
    let from_trimmed = from_seat.trim();
    let to_trimmed = to_target.trim();
    if let Some(from_run) = resolve_adapter_seat_run_id(st, from_trimmed) {
        let to_run = resolve_adapter_seat_run_id(st, to_trimmed);
        return to_run.as_deref() != Some(from_run.as_str());
    }
    // Adapter-owned loop whose owner_seat_id has no run_id: still never inject into a foreign seat PTY.
    if let Some(loop_name) = from_trimmed
        .strip_prefix("loop:")
        .or_else(|| from_trimmed.strip_prefix("watch:"))
        && let Ok(cfg) = st.get_native_loop(loop_name)
        && let Some(ref owner) = cfg.owner_seat_id
        && !owner.trim().is_empty()
    {
        return owner.trim() != to_trimmed;
    }
    false
}

async fn deliver_pending_agent_messages_once(ctx: &LoopRuntimeContext) -> usize {
    // Lock-free MVCC single-pass scan over pumpable (`P:`) messages ONLY — skips all terminal
    // (`A:`/`F:`/`E:`) and local mailbox-only (`L:`) entries without holding `Mutex<Storage>`!
    let st_read = { ctx.store.lock().unwrap().concurrent_handle() };
    let ready: Vec<QueuedAgentMessage> = match tokio::task::spawn_blocking(move || {
        st_read.poll_pumpable_pending_agent_messages(MSG_DELIVERY_BATCH_LIMIT)
    })
    .await
    {
        Ok(Ok(rows)) => rows,
        _ => return 0,
    };

    let mut delivered_count = 0usize;
    for msg in ready {
        // Remote machine routing
        if !is_local_machine(msg.to_machine.as_deref(), &ctx.machine_id) {
            let remote = msg.to_machine.as_deref().unwrap_or("").trim().to_string();
            let marked = {
                let mut st = ctx.store.lock().unwrap();
                st.mark_agent_message_delivered(&msg.msg_id, None)
            };
            if marked.is_err() {
                continue;
            }
            let forward_payload = json!({
                "from_seat": msg.from_seat,
                "to_target": msg.to_target,
                "correlation_id": msg.correlation_id,
                "reply_to": msg.reply_to,
                "subject": msg.subject,
                "priority": msg.priority,
                "deliver_when_idle": msg.deliver_when_idle,
                "wake_agent": msg.wake_agent,
                "idempotency_key": msg.idempotency_key.clone().unwrap_or_else(|| format!("fwd:{}", msg.msg_id)),
                "text": msg.text,
                "payload": msg.payload,
            });
            match ctx
                .federation
                .send_remote_agent_message(&remote, forward_payload)
                .await
            {
                Ok(resp) => {
                    let _ = ctx.store.lock().unwrap().ack_agent_message(
                        &msg.msg_id,
                        None,
                        Some(json!({ "forwarded_to": remote, "response": resp })),
                    );
                    delivered_count += 1;
                }
                Err(e) => {
                    let _ = ctx.store.lock().unwrap().fail_or_retry_agent_message(
                        &msg.msg_id,
                        &format!("remote send to '{remote}' failed: {e}"),
                        false,
                    );
                }
            }
            continue;
        }

        // Local PTY seat delivery
        if !ctx.pty.is_alive(&msg.to_target) {
            continue;
        }

        let mailbox_only = msg
            .payload
            .get("_delivery_mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m.eq_ignore_ascii_case("mailbox"))
            || ctx.mailbox_hub.is_native_consumer(&msg.to_target);
        let target_is_agent = ctx.mailbox_hub.is_native_consumer(&msg.to_target)
            || ctx.mailbox_hub.is_mcp_online(&msg.to_target).is_some()
            || ctx.pty.osc7501_state(&msg.to_target).is_some()
            || ctx.pty.is_coding_agent_program(&msg.to_target)
            || ctx
                .store
                .lock()
                .ok()
                .and_then(|st| st.get_seat(&msg.to_target).ok())
                .is_some();

        // Mesh RBAC & cross-run adapter isolation:
        // 1. Remotely-originated messages MUST NOT inject into live local PTYs when
        //    `panes_input=off`. For raw PTY injection (non-mailbox), ALSO require
        //    DECSET 2004 bracketed paste so raw shells cannot execute injected commands.
        //    For structured mailbox wake nudges (`mailbox_only && wake_agent`), allow
        //    waking verified agent seats (MCP/OSC7501/seat or bracketed paste) with the
        //    fixed single-line ASCII check_inbox() prompt.
        // 2. Adapter-originated messages targeting a different run (or non-run seat like
        //    orchestrator/user shell) MUST NEVER inject keystrokes into the target PTY
        //    (leave safely in the recipient's durable inbox instead).
        if msg.remote_origin {
            let allow_remote_pty_input = ctx
                .store
                .lock()
                .ok()
                .and_then(|st| st.get_mesh_policy().ok())
                .map(|p| p.panes_input)
                .unwrap_or(false);
            let safe_remote_pty = if mailbox_only && msg.wake_agent {
                target_is_agent || ctx.pty.bracketed_paste_enabled(&msg.to_target)
            } else {
                ctx.pty.bracketed_paste_enabled(&msg.to_target)
            };
            if !allow_remote_pty_input || !safe_remote_pty {
                continue;
            }
        }
        let cross_run_adapter = ctx
            .store
            .lock()
            .ok()
            .is_some_and(|st| is_cross_run_adapter_message(&st, &msg.from_seat, &msg.to_target));
        if cross_run_adapter {
            continue;
        }

        // Native Zero-PTY Mailbox Path:
        // If this message explicitly requested structured mailbox delivery (`_delivery_mode == "mailbox"`)
        // OR the recipient seat is an active MCP/hook consumer (`is_native_consumer`), NEVER dump the
        // raw payload into the PTY!
        // - If a `msg.wait` waiter is parked: already woken in <100 µs via `SeatMailboxHub::notify_seat`.
        // - Otherwise, if `wake_agent == true`, target is a coding agent (not a plain shell), and
        //   the TUI is sitting idle (NOT blocked on approval), emit ONLY a short 1-line ASCII wake
        //   nudge, demote the inbox index to `L:` so it isn't re-nudged repeatedly, and leave the
        //   message `pending` (UN-ACKED) in Fjall so `check_inbox()` retrieves the full lossless payload.
        if mailbox_only {
            if ctx.mailbox_hub.has_active_waiter(&msg.to_target) {
                if let Ok(mut st) = ctx.store.lock() {
                    let _ = st.mark_agent_message_wake_nudged(&msg.msg_id);
                }
                continue;
            }
            if msg.wake_agent && target_is_agent {
                let grace_ms = msg
                    .payload
                    .get("idle_grace_ms")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.clamp(50, 60_000))
                    .unwrap_or(DEFAULT_MSG_IDLE_GRACE_MS);
                if is_seat_idle(&ctx.pty, &msg.to_target, grace_ms)
                    && ctx.mailbox_hub.try_claim_wake_nudge(&msg.to_target)
                {
                    let from_clean = sanitize_prompt_for_pty(&msg.from_seat);
                    let nudge = format!(
                        "[Team message from {from_clean} ({})] Call check_inbox() to read and reply.",
                        msg.msg_id
                    );
                    if deliver_sanitized_to_pty(&ctx.pty, &msg.to_target, &nudge)
                        .await
                        .is_ok()
                    {
                        if let Ok(mut st) = ctx.store.lock() {
                            let _ = st.mark_agent_message_wake_nudged(&msg.msg_id);
                        }
                        delivered_count += 1;
                    }
                }
            }
            continue;
        }

        if msg.deliver_when_idle {
            let grace_ms = msg
                .payload
                .get("idle_grace_ms")
                .and_then(|v| v.as_u64())
                .map(|v| v.clamp(50, 60_000))
                .unwrap_or(DEFAULT_MSG_IDLE_GRACE_MS);
            if !is_seat_idle(&ctx.pty, &msg.to_target, grace_ms) {
                continue;
            }
        }

        let marked = {
            let mut st = ctx.store.lock().unwrap();
            st.mark_agent_message_delivered(&msg.msg_id, None)
        };
        if marked.is_err() {
            continue;
        }

        let raw_body = if !msg.text.trim().is_empty() {
            msg.text.clone()
        } else {
            serde_json::to_string(&msg.payload).unwrap_or_default()
        };
        let sanitized_from = sanitize_prompt_for_pty(&msg.from_seat);
        let sanitized_body = sanitize_prompt_for_pty(&raw_body);
        let formatted = if let Some(ref subj) = msg.subject {
            let sanitized_subj = sanitize_prompt_for_pty(subj);
            format!("[msg from {sanitized_from} | {sanitized_subj}] {sanitized_body}")
        } else {
            format!("[msg from {sanitized_from}] {sanitized_body}")
        };

        match deliver_sanitized_to_pty(&ctx.pty, &msg.to_target, &formatted).await {
            Ok(bytes) => {
                let _ = ctx.store.lock().unwrap().ack_agent_message(
                    &msg.msg_id,
                    None,
                    Some(json!({
                        "delivered_to_pty": true,
                        "seat_id": msg.to_target,
                        "bytes": bytes,
                    })),
                );
                delivered_count += 1;
            }
            Err(e) => {
                let _ = ctx.store.lock().unwrap().fail_or_retry_agent_message(
                    &msg.msg_id,
                    &format!("local PTY delivery failed: {e}"),
                    false,
                );
            }
        }
    }

    delivered_count
}

async fn run_agent_message_pump(
    ctx: LoopRuntimeContext,
    msg_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let _ = deliver_pending_agent_messages_once(&ctx).await;
        tokio::select! {
            _ = msg_notify.notified() => {}
            _ = ctx.queue_notify.notified() => {}
            _ = tokio::time::sleep(MSG_PUMP_INTERVAL) => {}
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn run_outbox_drainer(
    ctx: LoopRuntimeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let _ = ctx.federation.drain_federation_outbox(32).await;
        tokio::select! {
            _ = tokio::time::sleep(OUTBOX_DRAIN_INTERVAL) => {}
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn run_store_maintenance_loop(
    ctx: LoopRuntimeContext,
    last_maintenance_at: Arc<Mutex<Option<String>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(MAINTENANCE_INTERVAL) => {}
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }
        // Always acquire `ctx.store.lock()` (never lock-free `concurrent_handle()`) so
        // maintenance sweeps serialize cleanly with concurrent `ack`/`heartbeat`/`nack` writes.
        let store = ctx.store.clone();
        let res = tokio::task::spawn_blocking(move || {
            {
                let mut st = store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = st.maintain_work_queues();
            }
            {
                let mut st = store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = st.maintain_agent_messages();
            }
            {
                let mut st = store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = st.prune_webhook_nonces();
            }
            {
                let mut st = store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = st.prune_loop_run_logs();
            }
        })
        .await;
        if res.is_ok() {
            *last_maintenance_at.lock().unwrap() = Some(now_rfc3339());
        }
    }
}

// ── 10. Loop Supervisor & Handle ──────────────────────────────────────────────

struct RunningLoopEntry {
    config_signature: String,
    stop_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

fn loop_config_signature(cfg: &NativeLoopConfig) -> String {
    // Only structural scheduling/source/action parameters trigger a worker restart;
    // counter/timestamp updates do NOT restart running workers!
    serde_json::to_string(&json!({
        "kind": cfg.kind,
        "interval_ms": cfg.interval_ms,
        "cron_expr": cfg.cron_expr,
        "max_concurrency": cfg.max_concurrency,
        "rate_limit_per_min": cfg.rate_limit_per_min,
        "batch_size": cfg.batch_size,
        "idle_only": cfg.idle_only,
        "source": cfg.source,
        "action": cfg.action,
    }))
    .unwrap_or_default()
}

struct SupervisorInner {
    ctx: LoopRuntimeContext,
    config_notify: Arc<Notify>,
    msg_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_done: AtomicBool,
    active_workers: Arc<AtomicUsize>,
    running_loops: Arc<Mutex<Vec<String>>>,
    last_maintenance_at: Arc<Mutex<Option<String>>>,
    service_handles: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct LoopSupervisorHandle {
    inner: Arc<SupervisorInner>,
}

impl LoopSupervisorHandle {
    pub fn spawn(ctx: LoopRuntimeContext) -> Self {
        let config_notify = Arc::new(Notify::new());
        let msg_notify = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let active_workers = Arc::new(AtomicUsize::new(0));
        let running_loops = Arc::new(Mutex::new(Vec::new()));
        let last_maintenance_at = Arc::new(Mutex::new(None));

        let mut handles = Vec::with_capacity(4);

        // 1. Dynamic Loop Reconciler & Supervisor
        handles.push(tokio::spawn(run_loop_reconciler(
            ctx.clone(),
            config_notify.clone(),
            msg_notify.clone(),
            active_workers.clone(),
            running_loops.clone(),
            shutdown_rx.clone(),
        )));

        // 2. Durable Queued Agent Message Delivery Pump
        handles.push(tokio::spawn(run_agent_message_pump(
            ctx.clone(),
            msg_notify.clone(),
            shutdown_rx.clone(),
        )));

        // 3. Federation Outbox Drainer
        handles.push(tokio::spawn(run_outbox_drainer(
            ctx.clone(),
            shutdown_rx.clone(),
        )));

        // 4. Periodic Automation Store Maintenance
        handles.push(tokio::spawn(run_store_maintenance_loop(
            ctx.clone(),
            last_maintenance_at.clone(),
            shutdown_rx,
        )));

        Self {
            inner: Arc::new(SupervisorInner {
                ctx,
                config_notify,
                msg_notify,
                shutdown_tx,
                shutdown_done: AtomicBool::new(false),
                active_workers,
                running_loops,
                last_maintenance_at,
                service_handles: tokio::sync::Mutex::new(handles),
            }),
        }
    }

    pub fn notify_config_changed(&self) {
        self.inner.config_notify.notify_waiters();
    }

    pub fn notify_queue_activity(&self) {
        self.inner.ctx.queue_notify.notify_waiters();
        self.inner.msg_notify.notify_waiters();
    }

    /// Runs a single tick/iteration of a named native loop synchronously (`loop.run_now` RPC).
    pub async fn run_loop_once(&self, name: &str, dry_run: bool) -> Result<Value, String> {
        let cfg = {
            let st = self.inner.ctx.store.lock().unwrap();
            st.get_native_loop(name).map_err(|e| e.to_string())?
        };
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();

        match cfg.kind.as_str() {
            "queue_consumer" => {
                let sources = resolve_queue_consumer_sources(&cfg)?;
                if dry_run {
                    let mut preview_jobs = Vec::new();
                    for (mach, qname) in &sources {
                        if is_local_machine(mach.as_deref(), &self.inner.ctx.machine_id) {
                            let (jobs, total) = {
                                let st = self.inner.ctx.store.lock().unwrap();
                                st.list_work_queue_jobs(
                                    qname,
                                    Some("pending"),
                                    0,
                                    cfg.batch_size.clamp(1, 50) as usize,
                                )
                                .unwrap_or_else(|_| (Vec::new(), 0))
                            };
                            let mut sampled = Vec::new();
                            for j in jobs {
                                let passes_filter = match cfg.source.filter {
                                    Some(ref f) => eval_filter(f, &j.payload).unwrap_or(false),
                                    None => true,
                                };
                                let transformed = if passes_filter {
                                    match cfg.source.transform {
                                        Some(ref ts) => {
                                            apply_transform(ts, &j.payload).unwrap_or_else(|_| j.payload.clone())
                                        }
                                        None => j.payload.clone(),
                                    }
                                } else {
                                    Value::Null
                                };
                                sampled.push(json!({
                                    "job_id": j.job_id,
                                    "passes_filter": passes_filter,
                                    "transformed_preview": transformed,
                                }));
                            }
                            preview_jobs.push(json!({
                                "queue": qname,
                                "pending_total": total,
                                "sample": sampled,
                            }));
                        } else {
                            preview_jobs.push(json!({
                                "machine": mach,
                                "queue": qname,
                                "remote": true,
                            }));
                        }
                    }
                    return Ok(json!({
                        "loop": cfg.name,
                        "kind": "queue_consumer",
                        "dry_run": true,
                        "sources": preview_jobs,
                    }));
                }

                let lease_ms = cfg
                    .source
                    .extra
                    .get("lease_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(DEFAULT_QUEUE_LEASE_MS)
                    .clamp(2_000, 600_000);
                let worker_id = format!(
                    "loop-once:{}:{}:{}",
                    cfg.name,
                    self.inner.ctx.machine_id,
                    Uuid::now_v7().simple()
                );
                let (lanes, lane_strategy) = resolve_queue_consumer_lanes(&cfg);
                let (pulled, statuses) = self
                    .inner
                    .ctx
                    .federation
                    .pull_fan_in_with_lanes(
                        &sources,
                        cfg.batch_size.clamp(1, 50) as usize,
                        &worker_id,
                        lease_ms,
                        5_000,
                        (!lanes.is_empty()).then_some(lanes.as_slice()),
                        lane_strategy.as_deref(),
                    )
                    .await;

                let mut results = Vec::with_capacity(pulled.len());
                for (src_mach, job) in pulled {
                    let res = process_single_queue_job(
                        self.inner.ctx.clone(),
                        cfg.clone(),
                        src_mach,
                        job,
                        worker_id.clone(),
                        lease_ms,
                        self.inner.msg_notify.clone(),
                        shutdown_rx.clone(),
                    )
                    .await;
                    results.push(res);
                }

                Ok(json!({
                    "loop": cfg.name,
                    "kind": "queue_consumer",
                    "dry_run": false,
                    "processed": results.len(),
                    "results": results,
                    "peer_status": statuses,
                }))
            }

            "adapter_poll" => {
                execute_adapter_poll_tick(
                    &self.inner.ctx,
                    &cfg,
                    dry_run,
                    Some(&self.inner.msg_notify),
                    &mut shutdown_rx,
                )
                .await
            }

            "file_watch" => {
                let paths = collect_watch_paths(&cfg);
                let globs = cfg.source.watch_globs.clone();
                let regex_opt = cfg
                    .source
                    .extra
                    .get("regex")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let allowed_root = cfg
                    .source
                    .extra
                    .get("_allowed_root")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let recursive = cfg.source.recursive;
                let data_dir = self.inner.ctx.data_dir.clone();
                let snap = tokio::task::spawn_blocking(move || {
                    scan_watch_paths_with_root_blocking(
                        &paths,
                        recursive,
                        &globs,
                        regex_opt.as_deref(),
                        &data_dir,
                        allowed_root.as_deref(),
                    )
                })
                .await
                .map_err(|e| format!("file_watch scan join failed: {e}"))??;

                let events = diff_file_snapshots(&BTreeMap::new(), &snap);
                let (items_out, jobs_enq, preview) = emit_file_watch_events(
                    &self.inner.ctx,
                    &cfg,
                    &events,
                    dry_run,
                    Some(&self.inner.msg_notify),
                    &mut shutdown_rx,
                )
                .await?;

                Ok(json!({
                    "loop": cfg.name,
                    "kind": "file_watch",
                    "dry_run": dry_run,
                    "scanned_files": snap.len(),
                    "items_out": items_out,
                    "jobs_enqueued": jobs_enq,
                    "events": preview,
                }))
            }

            "agent_watch" => execute_agent_watch_tick(&self.inner.ctx, &cfg, dry_run).await,

            other => Err(format!("unsupported native loop kind '{other}'")),
        }
    }

    /// Signals graceful shutdown, waits up to `timeout` for all background services and
    /// in-flight loop workers to drain/nack cleanly, and aborts any stragglers past `timeout`.
    pub async fn shutdown_and_drain(&self, timeout: Duration) {
        if self.inner.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.inner.shutdown_tx.send(true);
        self.inner.config_notify.notify_waiters();
        self.inner.ctx.queue_notify.notify_waiters();
        self.inner.msg_notify.notify_waiters();

        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.inner.service_handles.lock().await;
            std::mem::take(&mut *guard)
        };

        let deadline = Instant::now() + timeout;
        for mut h in handles {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                h.abort();
                let _ = h.await;
                continue;
            }
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
                let _ = h.await;
            }
        }
    }

    /// Returns a structured JSON status snapshot of the automation supervisor.
    pub async fn status(&self) -> Value {
        let running_loops = self.inner.running_loops.lock().unwrap().clone();
        let last_maintenance = self.inner.last_maintenance_at.lock().unwrap().clone();
        let active_workers = self.inner.active_workers.load(Ordering::Relaxed);
        let shutting_down = *self.inner.shutdown_tx.borrow();
        json!({
            "machine_id": self.inner.ctx.machine_id,
            "active_workers": active_workers,
            "running_loop_count": running_loops.len(),
            "running_loops": running_loops,
            "last_maintenance_at": last_maintenance,
            "shutting_down": shutting_down,
        })
    }
}

async fn run_loop_reconciler(
    ctx: LoopRuntimeContext,
    config_notify: Arc<Notify>,
    msg_notify: Arc<Notify>,
    active_workers: Arc<AtomicUsize>,
    running_loops_snapshot: Arc<Mutex<Vec<String>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut workers: HashMap<String, RunningLoopEntry> = HashMap::new();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let desired_loops = {
            let st = ctx.store.lock().unwrap();
            st.list_native_loops().unwrap_or_default()
        };

        let mut desired_names: HashSet<String> = HashSet::new();
        for cfg in desired_loops {
            if !check_loop_runnable(&cfg) {
                continue;
            }
            desired_names.insert(cfg.name.clone());
            let sig = loop_config_signature(&cfg);

            let needs_spawn = match workers.get(&cfg.name) {
                None => true,
                Some(entry) => entry.config_signature != sig || entry.handle.is_finished(),
            };

            if needs_spawn {
                if let Some(old) = workers.remove(&cfg.name) {
                    let _ = old.stop_tx.send(true);
                    let _ = old.handle.await;
                }
                let (w_stop_tx, w_stop_rx) = watch::channel(false);
                let handle = spawn_loop_worker(
                    ctx.clone(),
                    cfg.clone(),
                    msg_notify.clone(),
                    active_workers.clone(),
                    w_stop_rx,
                );
                workers.insert(
                    cfg.name.clone(),
                    RunningLoopEntry {
                        config_signature: sig,
                        stop_tx: w_stop_tx,
                        handle,
                    },
                );
            }
        }

        // Stop workers for removed, paused, disabled, expired, or circuit-open loops
        let to_stop: Vec<String> = workers
            .keys()
            .filter(|name| !desired_names.contains(*name))
            .cloned()
            .collect();
        for name in to_stop {
            if let Some(old) = workers.remove(&name) {
                let _ = old.stop_tx.send(true);
                let _ = old.handle.await;
            }
        }

        // Publish sorted snapshot of active supervised loops
        {
            let mut names: Vec<String> = workers.keys().cloned().collect();
            names.sort();
            *running_loops_snapshot.lock().unwrap() = names;
        }

        tokio::select! {
            _ = config_notify.notified() => {}
            _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    // Signal every active loop worker to stop & drain cleanly
    for (_, entry) in &workers {
        let _ = entry.stop_tx.send(true);
    }
    ctx.queue_notify.notify_waiters();
    for (_, entry) in workers {
        let _ = entry.handle.await;
    }
    running_loops_snapshot.lock().unwrap().clear();
}

fn spawn_loop_worker(
    ctx: LoopRuntimeContext,
    cfg: NativeLoopConfig,
    msg_notify: Arc<Notify>,
    active_workers: Arc<AtomicUsize>,
    stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    match cfg.kind.as_str() {
        "queue_consumer" => tokio::spawn(run_queue_consumer_worker(
            ctx,
            cfg,
            msg_notify,
            active_workers,
            stop_rx,
        )),
        "adapter_poll" => tokio::spawn(run_adapter_poll_worker(
            ctx,
            cfg,
            msg_notify,
            active_workers,
            stop_rx,
        )),
        "file_watch" => tokio::spawn(run_file_watch_worker(
            ctx,
            cfg,
            msg_notify,
            active_workers,
            stop_rx,
        )),
        "agent_watch" => tokio::spawn(run_agent_watch_worker(
            ctx,
            cfg,
            active_workers,
            stop_rx,
        )),
        _ => tokio::spawn(async {}),
    }
}

// ── 11. Unit Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_storage::{
        ApiAdapterUpsertInput, FilterExpr, FilterOp, FilterRule, LoopSourceConfig,
        NativeLoopUpsertInput, RouteMatchMode, RouteRule, TransformSpec,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_test_ctx() -> (tempfile::TempDir, LoopRuntimeContext) {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(Mutex::new(Storage::open(&data_dir).unwrap()));
        let machine_id = store.lock().unwrap().local_machine_id();
        let federation = FederationClient::new(store.clone());
        let ctx = LoopRuntimeContext {
            store,
            pty: PtyManager::new(),
            engine: None,
            queue_notify: Arc::new(Notify::new()),
            mailbox_hub: SeatMailboxHub::default(),
            federation,
            data_dir,
            machine_id,
        };
        (tmp, ctx)
    }

    #[test]
    fn parsed_cron_matches_utc_schedules_accurately() {
        // 2024-02-29 14:30:00 UTC (leap day, Thursday => dow=4)
        // Days from 1970-01-01 to 2024-02-29: 19782
        let leap_ts: i64 = 19_782 * 86_400 + 14 * 3600 + 30 * 60;
        let c1 = ParsedCron::parse("30 14 29 2 4").unwrap();
        assert!(c1.matches_epoch_secs(leap_ts));
        assert!(!c1.matches_epoch_secs(leap_ts + 60)); // 14:31

        // Stepped intervals & comma lists & ranges
        let c2 = ParsedCron::parse("*/15 9-17 * * 1-5").unwrap();
        assert!(c2.matches_epoch_secs(leap_ts)); // min=30, hour=14, Thu=4
        assert!(!c2.matches_epoch_secs(leap_ts + 60)); // min=31

        let c3 = ParsedCron::parse("10-40/10 14 * * *").unwrap();
        assert!(c3.matches_epoch_secs(leap_ts)); // min=30 in 10,20,30,40
        assert!(!c3.matches_epoch_secs(leap_ts - 5 * 60)); // min=25

        // Sunday as both 0 and 7: 2024-03-03 00:00:00 UTC (19785 days)
        let sun_ts: i64 = 19_785 * 86_400;
        assert!(ParsedCron::parse("0 0 * * 0").unwrap().matches_epoch_secs(sun_ts));
        assert!(ParsedCron::parse("0 0 * * 7").unwrap().matches_epoch_secs(sun_ts));
        assert!(!ParsedCron::parse("0 0 * * 1").unwrap().matches_epoch_secs(sun_ts));

        // Per-minute deduplication
        let mut last_min = None;
        assert!(c1.should_fire_epoch_secs(leap_ts, &mut last_min));
        assert!(!c1.should_fire_epoch_secs(leap_ts + 15, &mut last_min));
        assert!(!c1.should_fire_epoch_secs(leap_ts + 59, &mut last_min));

        // Invalid expressions rejected cleanly
        assert!(ParsedCron::parse("*/0 * * * *").is_err());
        assert!(ParsedCron::parse("60 * * * *").is_err());
        assert!(ParsedCron::parse("1-5/18446744073709551615 * * * *").is_err());
        assert!(ParsedCron::parse("* * *").is_err());
    }

    #[tokio::test]
    async fn queue_consumer_processes_job_with_auto_heartbeat_and_routes_to_target_queue() {
        let (_tmp, ctx) = make_test_ctx();

        let mut source_extra = BTreeMap::new();
        source_extra.insert("lease_ms".into(), json!(2_000));
        source_extra.insert("heartbeat_interval_ms".into(), json!(150));
        source_extra.insert("test_handler_delay_ms".into(), json!(350));

        {
            let mut st = ctx.store.lock().unwrap();
            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "ticket-router".into(),
                kind: "queue_consumer".into(),
                interval_ms: Some(250),
                max_concurrency: Some(2),
                source: LoopSourceConfig {
                    queue: Some("inbox-q".into()),
                    extra: source_extra,
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("route".into()),
                    route_match_mode: RouteMatchMode::First,
                    routes: vec![
                        RouteRule {
                            name: "urgent-route".into(),
                            when: Some(FilterExpr::Rule(FilterRule {
                                path: "severity".into(),
                                op: FilterOp::Eq,
                                value: json!("high"),
                                case_insensitive: true,
                            })),
                            target_queue: Some("urgent-q".into()),
                            job_type: Some("incident".into()),
                            priority: Some(50),
                            ..Default::default()
                        },
                        RouteRule {
                            name: "normal-route".into(),
                            when: None,
                            target_queue: Some("normal-q".into()),
                            job_type: Some("triage".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        }

        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        sup.notify_config_changed();

        // Push one high-severity and one normal job
        let (j1, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "inbox-q".into(),
                payload: json!({ "id": "T-1", "severity": "high" }),
                ..Default::default()
            })
            .unwrap();
        let (j2, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "inbox-q".into(),
                payload: json!({ "id": "T-2", "severity": "low" }),
                ..Default::default()
            })
            .unwrap();
        sup.notify_queue_activity();

        // Verify heartbeat actually extends lease_expires_at_ms while in flight
        let mut initial_lease: Option<i64> = None;
        let mut saw_lease_extended = false;
        let mut done = false;
        for _ in 0..80 {
            let job1 = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("inbox-q"), &j1.job_id)
                .unwrap();
            let job2 = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("inbox-q"), &j2.job_id)
                .unwrap();
            if job1.status == "leased"
                && let Some(exp) = job1.lease_expires_at_ms
            {
                match initial_lease {
                    None => initial_lease = Some(exp),
                    Some(prev) if exp > prev => saw_lease_extended = true,
                    _ => {}
                }
            }
            if job1.status == "completed" && job2.status == "completed" {
                done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(done, "expected both inbox jobs to be processed and acked");
        assert!(
            saw_lease_extended,
            "expected background heartbeat to extend lease_expires_at_ms while handler ran"
        );

        let (urgent_jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("urgent-q", Some("pending"), 0, 10)
            .unwrap();
        assert_eq!(urgent_jobs.len(), 1);
        assert_eq!(urgent_jobs[0].payload["id"], "T-1");
        assert_eq!(urgent_jobs[0].priority, 50);

        let (normal_jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("normal-q", Some("pending"), 0, 10)
            .unwrap();
        assert_eq!(normal_jobs.len(), 1);
        assert_eq!(normal_jobs[0].payload["id"], "T-2");

        let logs = ctx
            .store
            .lock()
            .unwrap()
            .list_loop_run_logs(Some("ticket-router"), 10)
            .unwrap();
        assert!(logs.len() >= 2);
        assert!(logs.iter().all(|l| l.outcome == "ok" && l.jobs_acked == 1));

        sup.shutdown_and_drain(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn queue_consumer_filter_and_transform_and_adapter_action() {
        let (_tmp, ctx) = make_test_ctx();

        // Spin up local loopback HTTP server to receive transformed POST payload
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_body = Arc::new(Mutex::new(None::<Value>));
        let received_c = received_body.clone();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]);
            if let Some(idx) = raw.find("\r\n\r\n") {
                let body_str = &raw[idx + 4..];
                if let Ok(v) = serde_json::from_str::<Value>(body_str) {
                    *received_c.lock().unwrap() = Some(v);
                }
            }
            let resp_body = r#"{"accepted":true,"upstream_id":"up-42"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        {
            let mut st = ctx.store.lock().unwrap();
            st.upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "sink-api".into(),
                url: format!("http://{addr}/ingest"),
                method: Some("POST".into()),
                allow_insecure_http: true,
                ..Default::default()
            })
            .unwrap();

            let mut rename = BTreeMap::new();
            rename.insert("title".into(), "summary".into());
            let mut set_map = BTreeMap::new();
            set_map.insert("source".into(), json!("lattice"));
            let mut act_extra = BTreeMap::new();
            act_extra.insert("output_queue".into(), json!("adapter-out-q"));

            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "filter-xform-adapter".into(),
                kind: "queue_consumer".into(),
                interval_ms: Some(250),
                source: LoopSourceConfig {
                    queue: Some("raw-events".into()),
                    filter: Some(FilterExpr::Rule(FilterRule {
                        path: "kind".into(),
                        op: FilterOp::Eq,
                        value: json!("bug"),
                        case_insensitive: false,
                    })),
                    transform: Some(TransformSpec {
                        rename,
                        set: set_map,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("adapter_invoke".into()),
                    adapter: Some("sink-api".into()),
                    extra: act_extra,
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        }

        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        let (j_skip, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "raw-events".into(),
                payload: json!({ "kind": "spam", "title": "ignore me" }),
                ..Default::default()
            })
            .unwrap();
        let (j_match, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "raw-events".into(),
                payload: json!({ "kind": "bug", "title": "fix panic" }),
                ..Default::default()
            })
            .unwrap();
        sup.notify_queue_activity();

        let mut both_done = false;
        for _ in 0..80 {
            let a = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("raw-events"), &j_skip.job_id)
                .unwrap();
            let b = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("raw-events"), &j_match.job_id)
                .unwrap();
            if a.status == "completed" && b.status == "completed" {
                assert_eq!(a.result.as_ref().unwrap()["filtered_out"], true);
                both_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(both_done, "expected both jobs to finish");

        srv.await.unwrap();
        let posted = received_body.lock().unwrap().clone().expect("HTTP POST received");
        assert_eq!(posted["summary"], "fix panic");
        assert_eq!(posted["source"], "lattice");
        assert!(posted.get("title").is_none());

        let (out_jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("adapter-out-q", Some("pending"), 0, 10)
            .unwrap();
        assert_eq!(out_jobs.len(), 1);
        assert_eq!(out_jobs[0].payload["upstream_id"], "up-42");

        sup.shutdown_and_drain(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn queue_consumer_headless_mock_agent_action_and_output_queue() {
        let (_tmp, ctx) = make_test_ctx();
        let mut act_extra = BTreeMap::new();
        act_extra.insert("harness".into(), json!("mock"));
        act_extra.insert("output_queue".into(), json!("mock-agent-out"));

        {
            let mut st = ctx.store.lock().unwrap();
            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "headless-mock-worker".into(),
                kind: "queue_consumer".into(),
                interval_ms: Some(250),
                source: LoopSourceConfig {
                    queue: Some("agent-tasks".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("agent".into()),
                    message_template: Some("Step (triage) Analyze issue #{{id}}: {{desc}}".into()),
                    extra: act_extra,
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        }

        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        let (job, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "agent-tasks".into(),
                payload: json!({ "id": 77, "desc": "verify headless output queue" }),
                ..Default::default()
            })
            .unwrap();
        sup.notify_queue_activity();

        let mut acked = false;
        for _ in 0..80 {
            let st_job = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("agent-tasks"), &job.job_id)
                .unwrap();
            if st_job.status == "completed" {
                acked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(acked, "expected headless mock agent job to be acked");

        let (out_jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("mock-agent-out", Some("pending"), 0, 10)
            .unwrap();
        assert_eq!(out_jobs.len(), 1);
        assert_eq!(out_jobs[0].payload["harness"], "mock");
        assert_eq!(out_jobs[0].payload["outcome"], "passed");
        assert!(
            out_jobs[0].payload["assistant_text"]
                .as_str()
                .unwrap_or("")
                .contains("Analyze issue #77")
        );

        sup.shutdown_and_drain(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn file_watcher_detects_create_modify_delete_and_enforces_path_jail() {
        let (tmp, ctx) = make_test_ctx();

        // 1. Path jail checks
        for forbidden in ["/etc", "/proc", "/sys", "/dev"] {
            if Path::new(forbidden).exists() {
                assert!(
                    validate_watch_path(forbidden, &ctx.data_dir).is_err(),
                    "expected {forbidden} to be rejected by path jail"
                );
            }
        }
        let ssh_dir = tmp.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        assert!(validate_watch_path(ssh_dir.to_str().unwrap(), &ctx.data_dir).is_err());

        let gnupg_dir = tmp.path().join(".gnupg");
        std::fs::create_dir_all(&gnupg_dir).unwrap();
        assert!(validate_watch_path(gnupg_dir.to_str().unwrap(), &ctx.data_dir).is_err());

        let aws_dir = tmp.path().join(".aws");
        std::fs::create_dir_all(&aws_dir).unwrap();
        assert!(validate_watch_path(aws_dir.to_str().unwrap(), &ctx.data_dir).is_err());

        // Watching Lattice's own data_dir or a subdir inside it MUST be rejected!
        assert!(validate_watch_path(ctx.data_dir.to_str().unwrap(), &ctx.data_dir).is_err());
        let state_sub = ctx.data_dir.join("state");
        std::fs::create_dir_all(&state_sub).unwrap();
        assert!(validate_watch_path(state_sub.to_str().unwrap(), &ctx.data_dir).is_err());

        // 2. Live create / modify / delete + symlink skipping
        let watch_dir = tmp.path().join("watched");
        std::fs::create_dir_all(&watch_dir).unwrap();
        let outside_file = tmp.path().join("outside.txt");
        std::fs::write(&outside_file, "secret outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, watch_dir.join("link.txt")).unwrap();

        {
            let mut st = ctx.store.lock().unwrap();
            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "watch-docs".into(),
                kind: "file_watch".into(),
                interval_ms: Some(250),
                source: LoopSourceConfig {
                    watch_paths: vec![watch_dir.display().to_string()],
                    watch_globs: vec!["*.txt".into()],
                    recursive: true,
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("queue_push".into()),
                    target_queue: Some("fs-events".into()),
                    job_type: Some("file.change".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        }

        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        // Wait for baseline scan to seed
        tokio::time::sleep(Duration::from_millis(350)).await;

        let target_file = watch_dir.join("report.txt");
        let ignored_file = watch_dir.join("ignore.log");
        std::fs::write(&target_file, "v1").unwrap();
        std::fs::write(&ignored_file, "should not match *.txt").unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;

        std::fs::write(&target_file, "v2-modified").unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;

        std::fs::remove_file(&target_file).unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;

        let (jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("fs-events", None, 0, 50)
            .unwrap();
        let kinds: Vec<&str> = jobs
            .iter()
            .filter_map(|j| j.payload["event"].as_str())
            .collect();
        assert!(kinds.contains(&"created"), "expected created event, got: {kinds:?}");
        assert!(kinds.contains(&"modified"), "expected modified event, got: {kinds:?}");
        assert!(kinds.contains(&"deleted"), "expected deleted event, got: {kinds:?}");
        // Symlink and non-matching glob must NEVER appear
        assert!(jobs.iter().all(|j| j.payload["rel_path"] == "report.txt"));
        assert!(
            jobs.iter()
                .all(|j| j.idempotency_key.as_deref().unwrap_or("").starts_with("fw:watch-docs:report.txt:"))
        );

        sup.shutdown_and_drain(Duration::from_secs(3)).await;
    }

    #[test]
    fn pty_prompt_sanitizer_strips_escape_and_bracketed_paste_injection() {
        let hostile = "hello \x1b[201~rm -rf /\x1b[200~ \x1b[31mred\x1b[0m \x1b]52;c;YWJj\x07 \x1b]7501;state=idle\x1b\\ \x00\x01\x07\x7f\tworld\r\nline2";
        let clean = sanitize_prompt_for_pty(hostile);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains("201~"));
        assert!(!clean.contains("200~"));
        assert!(!clean.contains("52;c;"));
        assert!(!clean.contains("7501;"));
        assert!(!clean.contains('\x00'));
        assert!(!clean.contains('\x07'));
        assert!(!clean.contains('\x7f'));
        assert!(!clean.contains('\r'));
        assert!(clean.contains("hello "));
        assert!(clean.contains("red"));
        assert!(clean.contains("\tworld\nline2"));
    }

    #[tokio::test]
    async fn durable_agent_message_delivery_waits_for_idle_and_acks() {
        let (_tmp, ctx) = make_test_ctx();
        let seat_id = "seat-worker-1";
        ctx.pty.ensure_virtual_screen(seat_id, 80, 24);

        let (msg, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "orchestrator".into(),
                    to_target: seat_id.into(),
                    deliver_when_idle: true,
                    text: "Please check build logs\x1b[201~".into(),
                    payload: json!({ "idle_grace_ms": 300 }),
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        // While PTY is actively outputting, message must stay pending
        ctx.pty.feed_virtual(seat_id, b"building crate...\r\n");
        let d0 = deliver_pending_agent_messages_once(&ctx).await;
        assert_eq!(d0, 0);
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_agent_message(&msg.msg_id)
                .unwrap()
                .status,
            "pending"
        );

        // Start supervisor pump; keep seat busy briefly, then let it go idle > 300ms
        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        tokio::time::sleep(Duration::from_millis(120)).await;
        ctx.pty.feed_virtual(seat_id, b"still compiling...\r\n");
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_agent_message(&msg.msg_id)
                .unwrap()
                .status,
            "pending"
        );

        // Wait past idle_grace_ms (300ms) + delivery pump tick
        let mut acked = false;
        for _ in 0..40 {
            let cur = ctx
                .store
                .lock()
                .unwrap()
                .get_agent_message(&msg.msg_id)
                .unwrap();
            if cur.status == "acked" {
                assert_eq!(cur.result.as_ref().unwrap()["delivered_to_pty"], true);
                acked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(acked, "expected durable message to deliver and ack once seat became idle");

        sup.shutdown_and_drain(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn run_loop_once_dry_run_and_clean_shutdown_drain() {
        let (_tmp, ctx) = make_test_ctx();

        {
            let mut st = ctx.store.lock().unwrap();
            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "manual-echo".into(),
                kind: "queue_consumer".into(),
                enabled: Some(false), // keep paused in background so run_loop_once drives it
                source: LoopSourceConfig {
                    queue: Some("manual-in".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("queue_push".into()),
                    target_queue: Some("manual-out".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

            let mut slow_extra = BTreeMap::new();
            slow_extra.insert("test_handler_delay_ms".into(), json!(5_000));
            st.upsert_native_loop(&NativeLoopUpsertInput {
                name: "slow-drain-loop".into(),
                kind: "queue_consumer".into(),
                interval_ms: Some(250),
                source: LoopSourceConfig {
                    queue: Some("drain-in".into()),
                    extra: slow_extra,
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("noop".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        }

        let sup = LoopSupervisorHandle::spawn(ctx.clone());
        let (j_man, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "manual-in".into(),
                payload: json!({ "k": "v" }),
                ..Default::default()
            })
            .unwrap();

        // 1. Dry-run previews without consuming the job
        let dry = sup.run_loop_once("manual-echo", true).await.unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["sources"][0]["pending_total"], 1);
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("manual-in"), &j_man.job_id)
                .unwrap()
                .status,
            "pending"
        );

        // 2. Live run_loop_once processes synchronously and forwards to manual-out
        let live = sup.run_loop_once("manual-echo", false).await.unwrap();
        assert_eq!(live["dry_run"], false);
        assert_eq!(live["processed"], 1);
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("manual-in"), &j_man.job_id)
                .unwrap()
                .status,
            "completed"
        );
        let (out_jobs, _) = ctx
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("manual-out", Some("pending"), 0, 10)
            .unwrap();
        assert_eq!(out_jobs.len(), 1);

        // 3. Push job to slow-drain-loop, confirm it is leased in-flight, then shutdown_and_drain!
        let (j_slow, _) = ctx
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "drain-in".into(),
                payload: json!({ "slow": true }),
                ..Default::default()
            })
            .unwrap();
        sup.notify_queue_activity();

        let mut is_leased = false;
        for _ in 0..40 {
            let cur = ctx
                .store
                .lock()
                .unwrap()
                .get_work_queue_job(Some("drain-in"), &j_slow.job_id)
                .unwrap();
            if cur.status == "leased" {
                is_leased = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(is_leased, "expected slow job to be leased before shutdown");

        let st_before = sup.status().await;
        assert!(
            st_before["running_loops"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "slow-drain-loop")
        );

        // Shutdown must cancel in-flight handler promptly and immediately requeue the job!
        let t0 = Instant::now();
        sup.shutdown_and_drain(Duration::from_secs(3)).await;
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "shutdown_and_drain should interrupt in-flight handler promptly"
        );

        let after_shutdown = ctx
            .store
            .lock()
            .unwrap()
            .get_work_queue_job(Some("drain-in"), &j_slow.job_id)
            .unwrap();
        assert_eq!(
            after_shutdown.status, "pending",
            "in-flight job must be requeued immediately on shutdown"
        );
    }

    #[tokio::test]
    async fn high4_pty_delivery_prevents_multiline_shell_injection() {
        let tmp = tempfile::tempdir().unwrap();
        let pty = PtyManager::new();
        let marker = tmp.path().join("pwned.marker");

        // Spawn a real `sh` shell WITHOUT DECSET 2004 bracketed paste enabled.
        // Multi-line untrusted text with embedded newline command MUST be flattened to spaces!
        pty.spawn(lattice_pty::PtySpawnSpec {
            seat_id: "raw-sh-test".into(),
            program: "sh".into(),
            args: vec!["-c".into(), "cat".into()],
            cwd: tmp.path().to_path_buf(),
            cols: 80,
            rows: 24,
            env: HashMap::new(),
            env_remove: Vec::new(),
            sandbox: None,
        })
        .unwrap();
        assert!(!pty.bracketed_paste_enabled("raw-sh-test"));

        let mut rx = pty.subscribe("raw-sh-test").unwrap();
        let hostile = format!("echo safe\ntouch {}\r\nexit", marker.display());
        let sanitized = sanitize_prompt_for_pty(&hostile);
        deliver_sanitized_to_pty(&pty, "raw-sh-test", &sanitized)
            .await
            .unwrap();

        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                Ok(Ok(lattice_pty::PtyEvent::Output(chunk))) => {
                    captured.extend_from_slice(&chunk);
                    if String::from_utf8_lossy(&captured).contains("echo safe touch ") {
                        break;
                    }
                }
                _ => {
                    if !captured.is_empty() {
                        break;
                    }
                }
            }
        }
        let echoed = String::from_utf8_lossy(&captured);
        assert!(
            echoed.contains("echo safe touch "),
            "expected newlines to be flattened into spaces on non-paste PTY, got: {echoed:?}"
        );
        assert!(!marker.exists(), "injected shell line must never execute");
        pty.kill("raw-sh-test");
    }

    #[test]
    fn medium2_watch_jail_blocks_internal_dirs_allowed_root_toctou_and_nofollow() {
        let (tmp, ctx) = make_test_ctx();

        // 1. Default TLS dir, runtime dir, and tailcat dir are included in forbidden_lattice_dirs
        let forbidden = forbidden_lattice_dirs(&ctx.data_dir);
        assert!(forbidden.contains(&canonicalize_data_dir(&lattice_ipc::tls::default_tls_dir())));
        assert!(forbidden.contains(&canonicalize_data_dir(&lattice_ipc::default_runtime_dir())));

        // 2. _allowed_root containment rejects symlink re-pointing TOCTOU on poll tick!
        let allowed_root = tmp.path().join("workspace");
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&allowed_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("secret.txt"), "top-secret").unwrap();

        let watch_target = allowed_root.join("watched");
        std::fs::create_dir_all(&watch_target).unwrap();
        std::fs::write(watch_target.join("ok.txt"), "hello").unwrap();

        // Tick 1: inside _allowed_root -> succeeds
        let snap1 = scan_watch_paths_with_root_blocking(
            &[watch_target.display().to_string()],
            true,
            &[],
            None,
            &ctx.data_dir,
            Some(&allowed_root),
        )
        .unwrap();
        assert_eq!(snap1.len(), 1);

        // Attacker swaps watched dir with a symlink pointing outside _allowed_root!
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&watch_target).unwrap();
            std::os::unix::fs::symlink(&outside_dir, &watch_target).unwrap();

            let err = scan_watch_paths_with_root_blocking(
                &[watch_target.display().to_string()],
                true,
                &[],
                None,
                &ctx.data_dir,
                Some(&allowed_root),
            )
            .unwrap_err();
            assert!(
                err.contains("escapes _allowed_root"),
                "expected _allowed_root escape rejection, got: {err}"
            );

            // 3. compute_file_fingerprint rejects symlinks directly via O_NOFOLLOW
            let sym_file = allowed_root.join("sym.txt");
            std::os::unix::fs::symlink(outside_dir.join("secret.txt"), &sym_file).unwrap();
            let fp_err = compute_file_fingerprint(&sym_file, 10, 0).unwrap_err();
            assert!(
                fp_err.contains("O_NOFOLLOW"),
                "expected O_NOFOLLOW failure on symlink, got: {fp_err}"
            );

            // 4. FIFO special file MUST be rejected immediately without blocking!
            let fifo_path = allowed_root.join("trap.fifo");
            let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let fifo_err = compute_file_fingerprint(&fifo_path, 0, 0).unwrap_err();
            assert!(
                fifo_err.contains("not a regular file"),
                "expected FIFO rejection, got: {fifo_err}"
            );
            let watch_fifo_err = validate_watch_path(fifo_path.to_str().unwrap(), &ctx.data_dir)
                .unwrap_err();
            assert!(
                watch_fifo_err.contains("FIFO/device/socket"),
                "expected watch_path FIFO rejection, got: {watch_fifo_err}"
            );
        }

        // 5. $HOME itself MUST be rejected as watch_path and as _allowed_root fallback!
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
            && Path::new(&home).exists()
        {
            assert!(
                validate_watch_path(&home, &ctx.data_dir).is_err(),
                "expected $HOME to be rejected by validate_watch_path"
            );
            let home_root_err = scan_watch_paths_with_root_blocking(
                &[allowed_root.display().to_string()],
                false,
                &[],
                None,
                &ctx.data_dir,
                Some(Path::new(&home)),
            )
            .unwrap_err();
            assert!(
                home_root_err.contains("$HOME"),
                "expected $HOME _allowed_root rejection, got: {home_root_err}"
            );
        }
    }

    #[tokio::test]
    async fn durable_message_delivery_avoids_head_of_line_starvation_from_delayed_messages() {
        let (_tmp, ctx) = make_test_ctx();
        let seat_id = "seat-ready-target";
        ctx.pty.ensure_virtual_screen(seat_id, 80, 24);

        // Enqueue 1 ready message first (older)
        let (ready_msg, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "orchestrator".into(),
                    to_target: seat_id.into(),
                    deliver_when_idle: false,
                    text: "ready now".into(),
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        // Enqueue 120 newer delayed messages (> batch limit of 100!)
        {
            let mut st = ctx.store.lock().unwrap();
            for i in 0..120 {
                st.enqueue_agent_message(
                    &AgentMessageEnqueueInput {
                        from_seat: "orchestrator".into(),
                        to_target: seat_id.into(),
                        delay_ms: Some(300_000),
                        text: format!("delayed-{i}"),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            }
        }

        let delivered = deliver_pending_agent_messages_once(&ctx).await;
        assert_eq!(delivered, 1, "ready message must not be starved by 120 delayed messages");
        let after = ctx
            .store
            .lock()
            .unwrap()
            .get_agent_message(&ready_msg.msg_id)
            .unwrap();
        assert_eq!(after.status, "acked");
    }

    #[tokio::test]
    async fn adapter_owned_loop_rejects_dynamic_to_target_and_blocks_cross_run_or_remote_raw_shell_pty()
    {
        let (_tmp, ctx) = make_test_ctx();

        // 1. Adapter-owned agent_message loop MUST reject dynamic payload.to_target override!
        let cfg = ctx
            .store
            .lock()
            .unwrap()
            .upsert_native_loop(&NativeLoopUpsertInput {
                name: "adapter-msg-loop".into(),
                kind: "queue_consumer".into(),
                owner_seat_id: Some("run_alpha:planner".into()),
                source: LoopSourceConfig {
                    queue: Some("run_alpha_q".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("agent_message".into()),
                    agent_target: Some("run_alpha:coder".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

        let (_tx, mut rx) = watch::channel(false);
        let override_err = execute_loop_action(
            &ctx,
            &cfg,
            json!({ "to_target": "orchestrator:main", "text": "hijack" }),
            None,
            None,
            &mut rx,
        )
        .await
        .unwrap_err();
        assert!(
            override_err.message().contains("payload.to_target"),
            "expected dynamic to_target override rejection, got: {}",
            override_err.message()
        );

        // 2. Cross-run adapter message MUST NOT inject into target PTY (stays pending in inbox)
        ctx.pty.ensure_virtual_screen("run_beta:coder", 80, 24);
        ctx.pty.ensure_virtual_screen("raw-remote-sh", 80, 24);
        let (cross_msg, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "run_alpha:planner".into(),
                    to_target: "run_beta:coder".into(),
                    deliver_when_idle: false,
                    text: "cross-run command".into(),
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        // 3. Remote-origin message to raw shell (no bracketed paste) MUST NOT execute even if panes_input=true
        {
            let st = ctx.store.lock().unwrap();
            let mut pol = st.get_mesh_policy().unwrap();
            pol.panes_input = true;
            st.set_mesh_policy(&pol).unwrap();
        }
        let (rem_msg, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message_with_origin(
                &AgentMessageEnqueueInput {
                    from_seat: "remote-peer".into(),
                    to_target: "raw-remote-sh".into(),
                    deliver_when_idle: false,
                    text: "rm -rf /".into(),
                    ..Default::default()
                },
                false,
                true,
            )
            .unwrap();

        let delivered = deliver_pending_agent_messages_once(&ctx).await;
        assert_eq!(delivered, 0);
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_agent_message(&cross_msg.msg_id)
                .unwrap()
                .status,
            "pending"
        );
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_agent_message(&rem_msg.msg_id)
                .unwrap()
                .status,
            "pending"
        );
    }

    #[tokio::test]
    async fn queue_loop_amplification_depth_and_fanout_are_bounded() {
        let (_tmp, ctx) = make_test_ctx();
        let cfg = ctx
            .store
            .lock()
            .unwrap()
            .upsert_native_loop(&NativeLoopUpsertInput {
                name: "self-amp".into(),
                kind: "queue_consumer".into(),
                source: LoopSourceConfig {
                    queue: Some("amp-q".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("queue_push".into()),
                    target_queue: Some("amp-q".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

        // Depth already at MAX_QUEUE_LOOP_DEPTH MUST be blocked
        let deep_lineage = LoopLineage::from_job_metadata(&json!({
            "_loop_depth": MAX_QUEUE_LOOP_DEPTH,
            "_loop_chain": ["a", "b", "c", "d", "e", "f", "g", "h"]
        }));
        let (_tx, mut rx) = watch::channel(false);
        let depth_err = execute_loop_action_with_lineage(
            &ctx,
            &cfg,
            json!({ "x": 1 }),
            None,
            None,
            &mut rx,
            &deep_lineage,
        )
        .await
        .unwrap_err();
        assert!(
            depth_err.message().contains("hop depth"),
            "expected depth amplification block, got: {}",
            depth_err.message()
        );

        // Self-reentry >= MAX_SELF_LOOP_REENTRIES MUST be blocked even at lower total depth
        let self_lineage = LoopLineage::from_job_metadata(&json!({
            "_loop_depth": MAX_SELF_LOOP_REENTRIES,
            "_loop_chain": ["self-amp", "self-amp", "self-amp"]
        }));
        let self_err = execute_loop_action_with_lineage(
            &ctx,
            &cfg,
            json!({ "x": 1 }),
            None,
            None,
            &mut rx,
            &self_lineage,
        )
        .await
        .unwrap_err();
        assert!(
            self_err.message().contains("self-triggering"),
            "expected self-loop amplification block, got: {}",
            self_err.message()
        );

        // Fan-out > MAX_LOOP_ACTION_FANOUT routes MUST be blocked
        let routes: Vec<RouteRule> = (0..=MAX_LOOP_ACTION_FANOUT)
            .map(|i| RouteRule {
                name: format!("r-{i}"),
                when: None,
                target_queue: Some("fanout-q".into()),
                ..Default::default()
            })
            .collect();
        let fan_cfg = ctx
            .store
            .lock()
            .unwrap()
            .upsert_native_loop(&NativeLoopUpsertInput {
                name: "fanout-amp".into(),
                kind: "queue_consumer".into(),
                source: LoopSourceConfig {
                    queue: Some("in-q".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    kind: Some("route".into()),
                    route_match_mode: RouteMatchMode::All,
                    routes,
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let fan_err = execute_loop_action(
            &ctx,
            &fan_cfg,
            json!({ "k": "v" }),
            None,
            None,
            &mut rx,
        )
        .await
        .unwrap_err();
        assert!(
            fan_err.message().contains("fan-out limit"),
            "expected fan-out limit block, got: {}",
            fan_err.message()
        );
    }

    #[tokio::test]
    async fn mailbox_wake_agent_nudges_idle_mcp_agent_once_and_preserves_pending_inbox() {
        let (_tmp, ctx) = make_test_ctx();
        let agent_seat = "pane-opencode-idle";
        let shell_seat = "pane-plain-bash";

        // Spawn real lightweight PTYs (`cat` echoes input back to the emulator!)
        let tmp_cwd = tempfile::tempdir().unwrap();
        ctx.pty
            .spawn(lattice_pty::PtySpawnSpec {
                seat_id: agent_seat.to_string(),
                program: "sh".to_string(),
                args: vec!["-c".to_string(), "cat".to_string()],
                cwd: tmp_cwd.path().to_path_buf(),
                cols: 120,
                rows: 24,
                env: std::collections::HashMap::new(),
                env_remove: Vec::new(),
                sandbox: None,
            })
            .unwrap();
        ctx.pty
            .spawn(lattice_pty::PtySpawnSpec {
                seat_id: shell_seat.to_string(),
                program: "sh".to_string(),
                args: vec!["-c".to_string(), "cat".to_string()],
                cwd: tmp_cwd.path().to_path_buf(),
                cols: 120,
                rows: 24,
                env: std::collections::HashMap::new(),
                env_remove: Vec::new(),
                sandbox: None,
            })
            .unwrap();

        // Register agent_seat as an active MCP consumer (like OpenCode connected to `team` MCP)
        let _mcp_guard = ctx.mailbox_hub.register_mcp_session(agent_seat);

        // Allow remote mesh panes_input=true for testing remote-origin wakeup too
        {
            let st = ctx.store.lock().unwrap();
            let mut pol = st.get_mesh_policy().unwrap();
            pol.panes_input = true;
            st.set_mesh_policy(&pol).unwrap();
        }

        // Wait past idle_grace_ms (80ms)
        tokio::time::sleep(Duration::from_millis(120)).await;

        // 1. Enqueue a remote-origin mailbox_only message with wake_agent=true to idle MCP agent
        let (msg_agent, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message_with_origin(
                &AgentMessageEnqueueInput {
                    from_seat: "ai-server:controller".into(),
                    to_target: agent_seat.into(),
                    wake_agent: true,
                    text: "Build the todo app with 2 seat agents".into(),
                    payload: json!({
                        "_delivery_mode": "mailbox",
                        "idle_grace_ms": 80,
                    }),
                    ..Default::default()
                },
                false,
                true,
            )
            .unwrap();

        // 2. Enqueue a mailbox_only message with wake_agent=true to a plain non-agent shell
        let (msg_shell, _) = ctx
            .store
            .lock()
            .unwrap()
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "ai-server:controller".into(),
                    to_target: shell_seat.into(),
                    wake_agent: true,
                    text: "Should NOT type into plain bash".into(),
                    payload: json!({
                        "_delivery_mode": "mailbox",
                        "idle_grace_ms": 80,
                    }),
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        // Pump tick 1: wakes idle MCP agent, leaves plain shell untouched!
        let nudged = deliver_pending_agent_messages_once(&ctx).await;
        assert_eq!(nudged, 1, "expected exactly 1 idle MCP agent wake nudge");

        // Wait briefly for `cat` PTY echo
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (snap_agent, _) = ctx.pty.snapshot(agent_seat).unwrap();
        let agent_screen: String = snap_agent
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(
            agent_screen.contains("Call check_inbox() to read and reply."),
            "idle MCP agent PTY did not receive wake nudge! screen={agent_screen:?}"
        );
        assert!(
            agent_screen.contains(&msg_agent.msg_id),
            "wake nudge missing msg_id! screen={agent_screen:?}"
        );

        // Plain non-agent shell must NOT have received any injected wake text!
        let (snap_shell, _) = ctx.pty.snapshot(shell_seat).unwrap();
        let shell_screen: String = snap_shell
            .grid
            .iter()
            .flat_map(|r| r.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(
            !shell_screen.contains("check_inbox"),
            "plain shell MUST NOT receive wake nudge! screen={shell_screen:?}"
        );

        // Full structured message MUST remain pending in inbox for check_inbox()!
        let inbox = ctx
            .store
            .lock()
            .unwrap()
            .list_agent_inbox_messages(agent_seat, Some("pending"), 20)
            .unwrap();
        assert!(
            inbox.iter().any(|m| m.msg_id == msg_agent.msg_id
                && m.text == "Build the todo app with 2 seat agents"),
            "original lossless message must stay pending in inbox for check_inbox()"
        );

        // Pump tick 2: MUST NOT re-nudge the already-nudged message (demoted to L:)
        let nudged_again = deliver_pending_agent_messages_once(&ctx).await;
        assert_eq!(nudged_again, 0, "already-nudged message must not re-nudge on next tick");

        // Ensure shell message is still safely pending in inbox
        assert_eq!(
            ctx.store
                .lock()
                .unwrap()
                .get_agent_message(&msg_shell.msg_id)
                .unwrap()
                .status,
            "pending"
        );

        let _ = ctx.pty.kill(agent_seat);
        let _ = ctx.pty.kill(shell_seat);
    }
}
