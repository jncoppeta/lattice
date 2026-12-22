use std::collections::HashSet;

use fjall::{Database, Keyspace};
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::queue_store::{canonical_seat_slug, now_epoch_ms};
use crate::{StorageError, decode_ks_all, seat_id_matches};

pub const MAX_AGENT_MSG_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_AGENT_MSG_PAYLOAD_BYTES: usize = 512 * 1024;
pub const MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT: usize = 200;
pub const DEFAULT_AGENT_MSG_TTL_MS: u64 = 24 * 3_600_000;
pub const MAX_AGENT_MSG_TTL_MS: u64 = 30 * 86_400_000;
pub const DEFAULT_AGENT_MSG_LEASE_MS: u64 = 60_000;
pub const AGENT_MSG_TERMINAL_RETENTION_SECS: i64 = 72 * 3600;
pub const AGENT_MSG_TERMINAL_RETENTION_MS: i64 = 72 * 3_600_000;

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

fn default_max_attempts() -> u32 {
    5
}

fn opt_clean(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn inbox_key(to_target_slug: &str, msg_id: &str) -> String {
    format!("{to_target_slug}\0{msg_id}")
}

fn inbox_status_tag(status: &str) -> u8 {
    match status {
        "pending" => b'P',
        "delivered" => b'D',
        "acked" => b'A',
        "failed" => b'F',
        "expired" => b'E',
        _ => b'P',
    }
}

fn inbox_val(status: &str, msg_id: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(msg_id.len() + 2);
    v.push(inbox_status_tag(status));
    v.push(b':');
    v.extend_from_slice(msg_id.as_bytes());
    v
}

fn inbox_val_for_msg(msg: &QueuedAgentMessage, default_machine_id: &str) -> Vec<u8> {
    let tag = if msg.status == "pending" {
        let is_local_machine = msg
            .to_machine
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none_or(|m| {
                m.eq_ignore_ascii_case("local") || m.eq_ignore_ascii_case(default_machine_id)
            });
        let is_mailbox_only = msg
            .payload
            .get("_delivery_mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m.eq_ignore_ascii_case("mailbox"));
        // Keep `wake_agent == true` mailbox messages in `P:` so the delivery pump wakes idle
        // agents promptly; once nudged, `mark_message_wake_nudged` demotes ONLY the index to `L:`.
        if is_local_machine && is_mailbox_only && !msg.wake_agent {
            b'L'
        } else {
            b'P'
        }
    } else {
        inbox_status_tag(&msg.status)
    };
    let mut v = Vec::with_capacity(msg.msg_id.len() + 2);
    v.push(tag);
    v.push(b':');
    v.extend_from_slice(msg.msg_id.as_bytes());
    v
}

fn inbox_tag_matches(want: u8, have: u8) -> bool {
    if want == b'P' {
        have == b'P' || have == b'L'
    } else {
        want == have
    }
}

fn parse_inbox_val(bytes: &[u8]) -> (Option<u8>, &[u8]) {
    if bytes.len() > 2 && bytes[1] == b':' {
        (Some(bytes[0]), &bytes[2..])
    } else {
        (None, bytes)
    }
}

fn corr_key(correlation_id: &str, created_at_ms: i64, msg_id: &str) -> String {
    let ts = u64::try_from(created_at_ms.max(0)).unwrap_or(0);
    format!("{correlation_id}\0{ts:020}\0{msg_id}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedAgentMessage {
    pub msg_id: String,
    pub origin_machine_id: String,
    pub from_seat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_machine: Option<String>,
    pub to_target: String,
    pub to_target_slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default)]
    pub priority: i32,
    /// `"pending"` | `"delivered"` | `"acked"` | `"expired"` | `"failed"`
    pub status: String,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default)]
    pub deliver_when_idle: bool,
    #[serde(default)]
    pub wake_agent: bool,
    pub next_attempt_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_lease_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at: Option<String>,
    #[serde(default)]
    pub remote_origin: bool,
    pub created_at: String,
    pub created_at_ms: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentMessageEnqueueInput {
    pub from_seat: String,
    #[serde(default)]
    pub to_machine: Option<String>,
    pub to_target: String,
    #[serde(default)]
    pub correlation_id: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub max_attempts: Option<u32>,
    #[serde(default)]
    pub deliver_when_idle: bool,
    #[serde(default)]
    pub wake_agent: bool,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentMessageMaintenanceReport {
    pub expired: usize,
    pub reclaimed_leases: usize,
    pub failed_max_attempts: usize,
    pub pruned_terminal: usize,
}

fn load_msgs_by_index_prefix_status(
    ks_msgs: &Keyspace,
    ks_index: &Keyspace,
    prefix: &str,
    status_tag: Option<u8>,
) -> Result<Vec<QueuedAgentMessage>, StorageError> {
    let mut out = Vec::new();
    for guard in ks_index.prefix(prefix) {
        let val = guard.value()?;
        let (tag, id_bytes) = parse_inbox_val(&val);
        if let (Some(want), Some(have)) = (status_tag, tag)
            && !inbox_tag_matches(want, have)
        {
            continue;
        }
        if let Ok(msg_id) = std::str::from_utf8(id_bytes)
            && let Some(bytes) = ks_msgs.get(msg_id)?
            && let Ok(msg) = serde_json::from_slice::<QueuedAgentMessage>(&bytes)
        {
            out.push(msg);
        }
    }
    Ok(out)
}

fn load_msgs_by_index_prefix(
    ks_msgs: &Keyspace,
    ks_index: &Keyspace,
    prefix: &str,
) -> Result<Vec<QueuedAgentMessage>, StorageError> {
    load_msgs_by_index_prefix_status(ks_msgs, ks_index, prefix, None)
}

/// Scans `ks_inbox` & `ks_msgs` once at startup (or after maintenance) to build:
/// 1. `pending_by_to_slug` (`to_target_slug -> unexpired pending count`)
/// 2. `active_by_from_slug` (`from_seat_slug -> unexpired pending/delivered count`)
/// Avoids O(N) `decode_ks_all` scans during `msg.peers` and `ClientRole::Adapter` quota checks.
pub fn scan_active_msg_counts(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
) -> Result<
    (
        std::collections::HashMap<String, usize>,
        std::collections::HashMap<String, usize>,
    ),
    StorageError,
> {
    let now_ms = now_epoch_ms();
    let mut pending_by_to: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut active_by_from: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for guard in ks_inbox.iter() {
        let (k, v) = guard.into_inner()?;
        let (tag, id_bytes) = parse_inbox_val(&v);
        if matches!(tag, Some(b'A' | b'F' | b'E')) {
            continue;
        }
        let Some(msg) = std::str::from_utf8(id_bytes)
            .ok()
            .and_then(|id| ks_msgs.get(id).ok().flatten())
            .and_then(|bytes| serde_json::from_slice::<QueuedAgentMessage>(&bytes).ok())
        else {
            continue;
        };
        if msg.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
            continue;
        }
        if matches!(msg.status.as_str(), "pending" | "delivered") {
            let from_slug = canonical_seat_slug(&msg.from_seat);
            if !from_slug.is_empty() {
                *active_by_from.entry(from_slug).or_insert(0) += 1;
            }
        }
        if msg.status == "pending"
            && let Ok(key_str) = std::str::from_utf8(&k)
            && let Some((slug, _)) = key_str.split_once('\0')
        {
            *pending_by_to.entry(slug.to_string()).or_insert(0) += 1;
        }
    }
    Ok((pending_by_to, active_by_from))
}

/// Scans `ks_inbox` once (typically at startup or after maintenance) to build an exact
/// `to_target_slug -> pending_count` map without deserializing terminal messages.
pub fn scan_pending_counts_by_slug(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
) -> Result<std::collections::HashMap<String, usize>, StorageError> {
    Ok(scan_active_msg_counts(ks_msgs, ks_inbox)?.0)
}

/// Atomically enqueues an agent message across `agent_messages`, `agent_messages_inbox`, and
/// `agent_messages_by_corr` in a single `db.batch()`.
/// Honors `idempotency_key` deduplication (returns `(msg, deduplicated)`).
/// When `enforce_seat_limit` is `true`, caps active (`pending`/`delivered`) messages sent by
/// `from_seat` to `MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT` (200), returning `StorageError::CapacityExceeded`.
#[allow(clippy::too_many_arguments)]
pub fn enqueue_agent_message(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    ks_corr: &Keyspace,
    default_machine_id: &str,
    input: &AgentMessageEnqueueInput,
    enforce_seat_limit: bool,
) -> Result<(QueuedAgentMessage, bool), StorageError> {
    enqueue_agent_message_with_origin(
        db,
        ks_msgs,
        ks_inbox,
        ks_corr,
        default_machine_id,
        input,
        enforce_seat_limit,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn enqueue_agent_message_with_origin(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    ks_corr: &Keyspace,
    default_machine_id: &str,
    input: &AgentMessageEnqueueInput,
    enforce_seat_limit: bool,
    remote_origin: bool,
) -> Result<(QueuedAgentMessage, bool), StorageError> {
    enqueue_agent_message_with_origin_and_quota(
        db,
        ks_msgs,
        ks_inbox,
        ks_corr,
        default_machine_id,
        input,
        enforce_seat_limit,
        remote_origin,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn enqueue_agent_message_with_origin_and_quota(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    ks_corr: &Keyspace,
    default_machine_id: &str,
    input: &AgentMessageEnqueueInput,
    enforce_seat_limit: bool,
    remote_origin: bool,
    cached_active_from_count: Option<usize>,
) -> Result<(QueuedAgentMessage, bool), StorageError> {
    let from_seat = input.from_seat.trim();
    if from_seat.is_empty() || from_seat.len() > 128 || has_ctl(from_seat) {
        return Err(StorageError::InvalidInput(
            "from_seat must be 1..=128 printable characters".into(),
        ));
    }
    let to_target = input.to_target.trim();
    if to_target.is_empty() || to_target.len() > 128 || has_ctl(to_target) {
        return Err(StorageError::InvalidInput(
            "to_target must be 1..=128 printable characters".into(),
        ));
    }
    let to_target_slug = canonical_seat_slug(to_target);
    if to_target_slug.is_empty() {
        return Err(StorageError::InvalidInput(format!(
            "cannot derive canonical target slug from '{to_target}'"
        )));
    }
    let to_machine = opt_clean(input.to_machine.as_deref());
    if let Some(ref tm) = to_machine
        && (tm.len() > 64 || has_ctl(tm))
    {
        return Err(StorageError::InvalidInput("invalid to_machine".into()));
    }

    if input.text.len() > MAX_AGENT_MSG_TEXT_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "agent message text exceeds maximum size of {MAX_AGENT_MSG_TEXT_BYTES} bytes"
        )));
    }
    let payload_val = if input.payload.is_null() {
        json!({})
    } else {
        input.payload.clone()
    };
    if serde_json::to_vec(&payload_val)?.len() > MAX_AGENT_MSG_PAYLOAD_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "agent message payload exceeds maximum size of {MAX_AGENT_MSG_PAYLOAD_BYTES} bytes"
        )));
    }
    if input.text.trim().is_empty() && input.payload.is_null() {
        return Err(StorageError::InvalidInput(
            "agent message must provide non-empty 'text' or 'payload'".into(),
        ));
    }

    let subject = opt_clean(input.subject.as_deref());
    if let Some(ref s) = subject
        && (s.len() > 256 || has_ctl(s))
    {
        return Err(StorageError::InvalidInput(
            "agent message subject must be <= 256 printable characters".into(),
        ));
    }

    let idem = opt_clean(input.idempotency_key.as_deref());
    if let Some(ref ik) = idem
        && (ik.len() > 256 || has_ctl(ik))
    {
        return Err(StorageError::InvalidInput(
            "idempotency_key must be <= 256 printable characters".into(),
        ));
    }

    let reply_to = opt_clean(input.reply_to.as_deref());
    if let Some(ref rt) = reply_to
        && (rt.len() > 128 || has_ctl(rt))
    {
        return Err(StorageError::InvalidInput("invalid reply_to".into()));
    }

    let mut correlation_id = opt_clean(input.correlation_id.as_deref());
    if let Some(ref cid) = correlation_id
        && (cid.len() > 128 || has_ctl(cid))
    {
        return Err(StorageError::InvalidInput("invalid correlation_id".into()));
    }
    if correlation_id.is_none()
        && let Some(ref rt) = reply_to
    {
        if let Some(parent_bytes) = ks_msgs.get(rt)?
            && let Ok(parent) = serde_json::from_slice::<QueuedAgentMessage>(&parent_bytes)
        {
            correlation_id = Some(parent.correlation_id.unwrap_or_else(|| rt.clone()));
        } else {
            correlation_id = Some(rt.clone());
        }
    }

    let now_ms = now_epoch_ms();

    // Idempotency deduplication scoped to recipient inbox
    if let Some(ref ik) = idem {
        let inbox_pfx = format!("{to_target_slug}\0");
        for existing in load_msgs_by_index_prefix(ks_msgs, ks_inbox, &inbox_pfx)? {
            if existing.idempotency_key.as_deref() == Some(ik.as_str())
                && existing.expires_at_ms.is_none_or(|exp| exp > now_ms)
            {
                return Ok((existing, true));
            }
        }
    }

    // Per-seat active message quota for adapters (200 active messages).
    // Uses O(1) cached counter from StorageGuard when available (falls back to scan only if None).
    if enforce_seat_limit {
        let active_count = if let Some(cached) = cached_active_from_count {
            cached
        } else {
            let from_slug = canonical_seat_slug(from_seat);
            decode_ks_all::<QueuedAgentMessage>(ks_msgs)?
                .into_iter()
                .filter(|m| {
                    matches!(m.status.as_str(), "pending" | "delivered")
                        && m.expires_at_ms.is_none_or(|exp| exp > now_ms)
                        && (seat_id_matches(Some(&m.from_seat), from_seat)
                            || (!from_slug.is_empty()
                                && canonical_seat_slug(&m.from_seat) == from_slug))
                })
                .count()
        };
        if active_count >= MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT {
            return Err(StorageError::CapacityExceeded(format!(
                "seat '{from_seat}' reached active agent message limit of {MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT}"
            )));
        }
    }

    let delay_ms = input.delay_ms.unwrap_or(0).min(MAX_AGENT_MSG_TTL_MS);
    let next_attempt_at_ms =
        now_ms.saturating_add(i64::try_from(delay_ms).unwrap_or(i64::MAX));
    let ttl_ms = input
        .ttl_ms
        .map(|t| t.clamp(1, MAX_AGENT_MSG_TTL_MS))
        .unwrap_or(DEFAULT_AGENT_MSG_TTL_MS);
    let expires_at_ms = Some(now_ms.saturating_add(i64::try_from(ttl_ms).unwrap_or(i64::MAX)));

    let now = now_rfc3339();
    let msg = QueuedAgentMessage {
        msg_id: format!("am_{}", Uuid::now_v7().simple()),
        origin_machine_id: default_machine_id.to_string(),
        from_seat: from_seat.to_string(),
        to_machine,
        to_target: to_target.to_string(),
        to_target_slug: to_target_slug.clone(),
        correlation_id: correlation_id.clone(),
        reply_to,
        subject,
        priority: input.priority.unwrap_or(0).clamp(-100, 100),
        status: "pending".to_string(),
        attempts: 0,
        max_attempts: input.max_attempts.unwrap_or(default_max_attempts()).clamp(1, 50),
        deliver_when_idle: input.deliver_when_idle,
        wake_agent: input.wake_agent,
        next_attempt_at_ms,
        delivery_lease_expires_at_ms: None,
        expires_at_ms,
        idempotency_key: idem,
        text: input.text.clone(),
        payload: payload_val,
        result: None,
        last_error: None,
        delivered_at: None,
        acked_at: None,
        remote_origin,
        created_at: now.clone(),
        created_at_ms: now_ms,
        updated_at: now,
    };

    let mut batch = db.batch();
    batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
    batch.insert(
        ks_inbox,
        inbox_key(&msg.to_target_slug, &msg.msg_id),
        inbox_val_for_msg(&msg, &msg.origin_machine_id),
    );
    if let Some(ref cid) = msg.correlation_id {
        batch.insert(
            ks_corr,
            corr_key(cid, msg.created_at_ms, &msg.msg_id),
            msg.msg_id.as_bytes(),
        );
    }
    batch.commit()?;
    Ok((msg, false))
}

/// Polls ready `"pending"` messages for a target seat/pane, honoring `to_machine`, `deliver_when_idle`,
/// `next_attempt_at_ms`, and `expires_at_ms`. Ordered by `(priority DESC, created_at_ms ASC)`.
pub fn poll_pending_messages_for_target(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    to_machine: Option<&str>,
    to_target: &str,
    is_idle: bool,
    limit: usize,
) -> Result<Vec<QueuedAgentMessage>, StorageError> {
    let slug = canonical_seat_slug(to_target);
    if slug.is_empty() {
        return Ok(Vec::new());
    }
    let now_ms = now_epoch_ms();
    let machine_filter = opt_clean(to_machine);
    let prefix = format!("{slug}\0");
    let mut rows: Vec<QueuedAgentMessage> =
        load_msgs_by_index_prefix_status(ks_msgs, ks_inbox, &prefix, Some(b'P'))?
        .into_iter()
        .filter(|m| {
            if m.status != "pending" {
                return false;
            }
            if m.next_attempt_at_ms > now_ms {
                return false;
            }
            if m.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                return false;
            }
            if m.deliver_when_idle && !is_idle {
                return false;
            }
            if let (Some(want_m), Some(msg_m)) = (machine_filter.as_deref(), m.to_machine.as_deref())
                && !want_m.eq_ignore_ascii_case(msg_m)
            {
                return false;
            }
            true
        })
        .collect();

    rows.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
            .then_with(|| a.msg_id.cmp(&b.msg_id))
    });
    let cap = limit.clamp(1, 200);
    rows.truncate(cap);
    Ok(rows)
}

/// Lists messages in a recipient's inbox (newest first), optionally filtered by `status`.
/// Lazily transitions any encountered overdue TTL `"pending"` messages to `"expired"` (`E:`) in
/// Fjall and returns `(rows, expired_count)` so cached `pending_agent_msg_counts` never drifts.
pub fn list_inbox_messages_with_expiry(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    recipient: &str,
    status: Option<&str>,
    limit: usize,
) -> Result<(Vec<QueuedAgentMessage>, usize), StorageError> {
    let slug = canonical_seat_slug(recipient);
    if slug.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let prefix = format!("{slug}\0");
    let status_clean = status
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
    let status_tag = status_clean.map(|s| inbox_status_tag(&s.to_ascii_lowercase()));
    let mut rows = load_msgs_by_index_prefix_status(ks_msgs, ks_inbox, &prefix, status_tag)?;
    let mut expired_msgs: Vec<QueuedAgentMessage> = Vec::new();
    if let Some(sf) = status_clean {
        let now_ms = now_epoch_ms();
        let is_pending = sf.eq_ignore_ascii_case("pending");
        rows.retain(|m| {
            if !m.status.eq_ignore_ascii_case(sf) {
                return false;
            }
            if is_pending {
                if m.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                    expired_msgs.push(m.clone());
                    return false;
                }
                if m.next_attempt_at_ms > now_ms {
                    return false;
                }
            }
            true
        });
    }
    let expired_count = expired_msgs.len();
    if !expired_msgs.is_empty() {
        let now_rfc = now_rfc3339();
        let mut batch = db.batch();
        for mut em in expired_msgs {
            em.status = "expired".to_string();
            em.delivery_lease_expires_at_ms = None;
            em.updated_at = now_rfc.clone();
            if let Ok(bytes) = serde_json::to_vec(&em) {
                batch.insert(ks_msgs, &em.msg_id, bytes);
                batch.insert(
                    ks_inbox,
                    inbox_key(&em.to_target_slug, &em.msg_id),
                    inbox_val("expired", &em.msg_id),
                );
            }
        }
        let _ = batch.commit();
    }
    rows.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.msg_id.cmp(&a.msg_id))
    });
    rows.truncate(limit.clamp(1, 500));
    Ok((rows, expired_count))
}

/// Lists messages in a recipient's inbox (newest first), optionally filtered by `status`.
pub fn list_inbox_messages(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    recipient: &str,
    status: Option<&str>,
    limit: usize,
) -> Result<Vec<QueuedAgentMessage>, StorageError> {
    let slug = canonical_seat_slug(recipient);
    if slug.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = format!("{slug}\0");
    let status_clean = status
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
    let status_tag = status_clean.map(|s| inbox_status_tag(&s.to_ascii_lowercase()));
    let mut rows = load_msgs_by_index_prefix_status(ks_msgs, ks_inbox, &prefix, status_tag)?;
    if let Some(sf) = status_clean {
        let now_ms = now_epoch_ms();
        let is_pending = sf.eq_ignore_ascii_case("pending");
        rows.retain(|m| {
            if !m.status.eq_ignore_ascii_case(sf) {
                return false;
            }
            if is_pending {
                if m.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                    return false;
                }
                if m.next_attempt_at_ms > now_ms {
                    return false;
                }
            }
            true
        });
    }
    rows.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.msg_id.cmp(&a.msg_id))
    });
    rows.truncate(limit.clamp(1, 500));
    Ok(rows)
}

/// Single-pass lock-free-friendly poll for the background delivery pump.
/// Skips all terminal (`A:`/`F:`/`E:`), delivered (`D:`), AND local mailbox-only (`L:`) entries
/// in `ks_inbox` without touching `ks_msgs` or deserializing JSON!
pub fn poll_pumpable_pending_messages(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    limit: usize,
) -> Result<Vec<QueuedAgentMessage>, StorageError> {
    let now_ms = now_epoch_ms();
    let mut due: Vec<QueuedAgentMessage> = Vec::new();
    for guard in ks_inbox.iter() {
        let val = guard.value()?;
        let (tag, id_bytes) = parse_inbox_val(&val);
        // Only pumpable pending (`P:`) or legacy untagged (`None`) rows need inspection!
        if !matches!(tag, Some(b'P') | None) {
            continue;
        }
        if let Ok(msg_id) = std::str::from_utf8(id_bytes)
            && let Some(bytes) = ks_msgs.get(msg_id)?
            && let Ok(m) = serde_json::from_slice::<QueuedAgentMessage>(&bytes)
            && m.status == "pending"
            && m.next_attempt_at_ms <= now_ms
            && m.expires_at_ms.is_none_or(|exp| exp > now_ms)
        {
            due.push(m);
        }
    }
    due.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
            .then_with(|| a.msg_id.cmp(&b.msg_id))
    });
    due.truncate(limit.clamp(1, 200));
    Ok(due)
}

/// Lists agent messages with optional `recipient`, `from_seat`, `thread_id` (`correlation_id`),
/// and `status` filters plus pagination `(offset, limit)`.
#[allow(clippy::too_many_arguments)]
pub fn list_agent_messages(
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    ks_corr: &Keyspace,
    recipient: Option<&str>,
    from_seat: Option<&str>,
    thread_id: Option<&str>,
    status: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<QueuedAgentMessage>, usize), StorageError> {
    let tid_clean = opt_clean(thread_id);
    let rec_clean = opt_clean(recipient);
    let from_clean = opt_clean(from_seat);
    let status_clean = status
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));

    let mut rows = if let Some(ref tid) = tid_clean {
        let mut seen = HashSet::new();
        let mut thread_msgs = Vec::new();
        // Include root message if `tid` itself is a msg_id referenced via reply_to
        if let Some(root_bytes) = ks_msgs.get(tid)?
            && let Ok(root_msg) = serde_json::from_slice::<QueuedAgentMessage>(&root_bytes)
            && seen.insert(root_msg.msg_id.clone())
        {
            thread_msgs.push(root_msg);
        }
        for m in load_msgs_by_index_prefix(ks_msgs, ks_corr, &format!("{tid}\0"))? {
            if seen.insert(m.msg_id.clone()) {
                thread_msgs.push(m);
            }
        }
        thread_msgs
    } else if let Some(ref rec) = rec_clean {
        let slug = canonical_seat_slug(rec);
        if slug.is_empty() {
            Vec::new()
        } else {
            load_msgs_by_index_prefix(ks_msgs, ks_inbox, &format!("{slug}\0"))?
        }
    } else if let Some(sf) = status_clean {
        // Fast status-tagged index scan avoids decoding terminal rows when filtering by status
        let want_tag = inbox_status_tag(&sf.to_ascii_lowercase());
        let mut out = Vec::new();
        for guard in ks_inbox.iter() {
            let val = guard.value()?;
            let (tag, id_bytes) = parse_inbox_val(&val);
            if let Some(have) = tag
                && !inbox_tag_matches(want_tag, have)
            {
                continue;
            }
            if let Ok(msg_id) = std::str::from_utf8(id_bytes)
                && let Some(bytes) = ks_msgs.get(msg_id)?
                && let Ok(msg) = serde_json::from_slice::<QueuedAgentMessage>(&bytes)
            {
                out.push(msg);
            }
        }
        out
    } else {
        decode_ks_all::<QueuedAgentMessage>(ks_msgs)?
    };

    if let Some(ref rec) = rec_clean {
        let slug = canonical_seat_slug(rec);
        rows.retain(|m| {
            m.to_target_slug == slug || seat_id_matches(Some(&m.to_target), rec)
        });
    }
    if let Some(ref from) = from_clean {
        let f_slug = canonical_seat_slug(from);
        rows.retain(|m| {
            seat_id_matches(Some(&m.from_seat), from)
                || (!f_slug.is_empty() && canonical_seat_slug(&m.from_seat) == f_slug)
        });
    }
    if let Some(sf) = status_clean {
        rows.retain(|m| m.status.eq_ignore_ascii_case(sf));
    }

    if tid_clean.is_some() {
        // Chronological order for threads
        rows.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.msg_id.cmp(&b.msg_id))
        });
    } else {
        // Newest first for general listings
        rows.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.msg_id.cmp(&a.msg_id))
        });
    }

    let total = rows.len();
    let cap = limit.clamp(1, 1000);
    let page = rows.into_iter().skip(offset).take(cap).collect();
    Ok((page, total))
}

pub fn get_agent_message(
    ks_msgs: &Keyspace,
    msg_id: &str,
) -> Result<QueuedAgentMessage, StorageError> {
    let Some(bytes) = ks_msgs.get(msg_id.trim())? else {
        return Err(StorageError::NotFound(format!(
            "agent message '{msg_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

/// Demotes a `"pending"` message's inbox index tag from pumpable (`P:`) to local-mailbox (`L:`)
/// after an idle-agent wake nudge has been emitted. Leaves `msg.status == "pending"` intact so
/// `check_inbox()` / `msg.inbox` still reads and acks the full lossless message, while preventing
/// the background delivery pump from re-nudging the same message on subsequent ticks.
pub fn mark_message_wake_nudged(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    msg_id: &str,
) -> Result<(), StorageError> {
    let msg = get_agent_message(ks_msgs, msg_id)?;
    if msg.status != "pending" {
        return Ok(());
    }
    let mut val = Vec::with_capacity(msg.msg_id.len() + 2);
    val.push(b'L');
    val.push(b':');
    val.extend_from_slice(msg.msg_id.as_bytes());
    let mut batch = db.batch();
    batch.insert(ks_inbox, inbox_key(&msg.to_target_slug, &msg.msg_id), val);
    batch.commit()?;
    Ok(())
}

/// Marks a `"pending"` message as `"delivered"` with a delivery visibility lease (`lease_ms`).
pub fn mark_message_delivered(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    msg_id: &str,
    lease_ms: Option<u64>,
) -> Result<QueuedAgentMessage, StorageError> {
    let mut msg = get_agent_message(ks_msgs, msg_id)?;
    let now_ms = now_epoch_ms();
    let now = now_rfc3339();
    if msg.status != "pending" {
        return Err(StorageError::InvalidInput(format!(
            "cannot mark message '{msg_id}' delivered from status '{}'",
            msg.status
        )));
    }
    if msg.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        msg.status = "expired".to_string();
        msg.updated_at = now;
        let mut batch = db.batch();
        batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
        batch.insert(
            ks_inbox,
            inbox_key(&msg.to_target_slug, &msg.msg_id),
            inbox_val(&msg.status, &msg.msg_id),
        );
        batch.commit()?;
        return Err(StorageError::InvalidInput(format!(
            "agent message '{msg_id}' has expired"
        )));
    }
    let eff_lease = lease_ms
        .unwrap_or(DEFAULT_AGENT_MSG_LEASE_MS)
        .clamp(1_000, 3_600_000);
    msg.status = "delivered".to_string();
    msg.attempts = msg.attempts.saturating_add(1);
    msg.delivered_at = Some(now.clone());
    msg.delivery_lease_expires_at_ms =
        Some(now_ms.saturating_add(i64::try_from(eff_lease).unwrap_or(i64::MAX)));
    msg.updated_at = now;

    let mut batch = db.batch();
    batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
    batch.insert(
        ks_inbox,
        inbox_key(&msg.to_target_slug, &msg.msg_id),
        inbox_val_for_msg(&msg, &msg.origin_machine_id),
    );
    batch.commit()?;
    Ok(msg)
}

/// Acknowledges an active (`"pending"` or `"delivered"`) agent message.
/// If `caller_seat_opt` is `Some`, enforces recipient ownership (returning `StorageError::Forbidden`
/// if another seat attempts to ack someone else's message).
/// Returns `(updated_msg, was_pending)`.
pub fn ack_agent_message(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    msg_id: &str,
    caller_seat_opt: Option<&str>,
    result: Option<Value>,
) -> Result<(QueuedAgentMessage, bool), StorageError> {
    let mut msg = get_agent_message(ks_msgs, msg_id)?;
    if let Some(raw_caller) = caller_seat_opt {
        let caller = raw_caller.trim();
        if caller.is_empty() || caller.eq_ignore_ascii_case("all") {
            return Err(StorageError::Forbidden(format!(
                "invalid caller seat '{raw_caller}' cannot acknowledge message '{msg_id}'"
            )));
        }
        let caller_slug = canonical_seat_slug(caller);
        let is_recipient = seat_id_matches(Some(&msg.to_target), caller)
            || (!caller_slug.is_empty() && caller_slug == msg.to_target_slug);
        if !is_recipient {
            return Err(StorageError::Forbidden(format!(
                "seat '{caller}' cannot acknowledge message '{msg_id}' addressed to '{}'",
                msg.to_target
            )));
        }
    }
    if !matches!(msg.status.as_str(), "pending" | "delivered") {
        return Err(StorageError::InvalidInput(format!(
            "cannot ack agent message '{msg_id}' in status '{}'",
            msg.status
        )));
    }
    let was_pending = msg.status == "pending";
    let clean_result = result.filter(|v| !v.is_null());
    if let Some(ref rv) = clean_result
        && serde_json::to_vec(rv)?.len() > MAX_AGENT_MSG_PAYLOAD_BYTES
    {
        return Err(StorageError::InvalidInput(format!(
            "agent message ack result exceeds maximum size of {MAX_AGENT_MSG_PAYLOAD_BYTES} bytes"
        )));
    }
    let now = now_rfc3339();
    msg.status = "acked".to_string();
    msg.delivery_lease_expires_at_ms = None;
    msg.result = clean_result;
    msg.acked_at = Some(now.clone());
    msg.updated_at = now;

    let mut batch = db.batch();
    batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
    batch.insert(
        ks_inbox,
        inbox_key(&msg.to_target_slug, &msg.msg_id),
        inbox_val_for_msg(&msg, &msg.origin_machine_id),
    );
    batch.commit()?;
    Ok((msg, was_pending))
}

/// Atomically acknowledges multiple agent messages for the same recipient in ONE single
/// Fjall `db.batch().commit()`, reducing 15x WAL commits to 1 during multi-lane `msg.wait`
/// and `msg.inbox` bursts. Returns `(acked_messages, pending_decrement_count, active_from_decrements)`.
pub fn ack_agent_messages_batch(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    msgs: Vec<QueuedAgentMessage>,
    caller_seat_opt: Option<&str>,
    result: Option<Value>,
) -> Result<(Vec<QueuedAgentMessage>, Vec<(String, usize)>, Vec<(String, usize)>), StorageError> {
    if msgs.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let clean_result = result.filter(|v| !v.is_null());
    if let Some(ref rv) = clean_result
        && serde_json::to_vec(rv)?.len() > MAX_AGENT_MSG_PAYLOAD_BYTES
    {
        return Err(StorageError::InvalidInput(format!(
            "agent message ack result exceeds maximum size of {MAX_AGENT_MSG_PAYLOAD_BYTES} bytes"
        )));
    }
    let now = now_rfc3339();
    let mut batch = db.batch();
    let mut updated = Vec::with_capacity(msgs.len());
    let mut pending_decs: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut from_decs: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut dirty = false;

    for mut msg in msgs {
        if let Some(raw_caller) = caller_seat_opt {
            let caller = raw_caller.trim();
            let caller_slug = canonical_seat_slug(caller);
            let is_recipient = !caller.is_empty()
                && !caller.eq_ignore_ascii_case("all")
                && (seat_id_matches(Some(&msg.to_target), caller)
                    || (!caller_slug.is_empty() && caller_slug == msg.to_target_slug));
            if !is_recipient {
                updated.push(msg);
                continue;
            }
        }
        if !matches!(msg.status.as_str(), "pending" | "delivered") {
            updated.push(msg);
            continue;
        }
        let was_pending = msg.status == "pending";
        msg.status = "acked".to_string();
        msg.delivery_lease_expires_at_ms = None;
        msg.result = clean_result.clone();
        msg.acked_at = Some(now.clone());
        msg.updated_at = now.clone();

        batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
        batch.insert(
            ks_inbox,
            inbox_key(&msg.to_target_slug, &msg.msg_id),
            inbox_val_for_msg(&msg, &msg.origin_machine_id),
        );
        dirty = true;
        if was_pending {
            *pending_decs.entry(msg.to_target_slug.clone()).or_insert(0) += 1;
        }
        *from_decs.entry(msg.from_seat.clone()).or_insert(0) += 1;
        updated.push(msg);
    }

    if dirty {
        batch.commit()?;
    }
    Ok((
        updated,
        pending_decs.into_iter().collect(),
        from_decs.into_iter().collect(),
    ))
}

/// Records a delivery/processing failure on an active message, either requeuing with exponential
/// backoff or marking `"failed"` when `force_fail == true` or `attempts >= max_attempts`.
/// Returns `(updated_msg, prev_status)`.
pub fn fail_or_retry_agent_message(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    msg_id: &str,
    err: &str,
    force_fail: bool,
) -> Result<(QueuedAgentMessage, String), StorageError> {
    let mut msg = get_agent_message(ks_msgs, msg_id)?;
    if !matches!(msg.status.as_str(), "pending" | "delivered") {
        return Err(StorageError::InvalidInput(format!(
            "cannot fail/retry agent message '{msg_id}' in status '{}'",
            msg.status
        )));
    }
    let prev_status = msg.status.clone();
    let now_ms = now_epoch_ms();
    let now = now_rfc3339();
    let err_clean = err.trim();
    if !err_clean.is_empty() {
        msg.last_error = Some(err_clean.chars().take(4096).collect());
    }
    msg.delivery_lease_expires_at_ms = None;

    if force_fail || msg.attempts >= msg.max_attempts {
        msg.status = "failed".to_string();
    } else if msg.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        msg.status = "expired".to_string();
    } else {
        let shift = msg.attempts.saturating_sub(1).min(8);
        let delay_ms = (5_000u64.saturating_mul(1u64 << shift)).min(300_000);
        msg.status = "pending".to_string();
        msg.next_attempt_at_ms = now_ms.saturating_add(delay_ms as i64);
    }
    msg.updated_at = now;

    let mut batch = db.batch();
    batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
    batch.insert(
        ks_inbox,
        inbox_key(&msg.to_target_slug, &msg.msg_id),
        inbox_val_for_msg(&msg, &msg.origin_machine_id),
    );
    batch.commit()?;
    Ok((msg, prev_status))
}

/// Runs periodic maintenance across `agent_messages`, `agent_messages_inbox`, and
/// `agent_messages_by_corr`:
/// 1. Marks overdue active messages `"expired"`.
/// 2. Reclaims expired delivery leases (requeuing with backoff or failing at `max_attempts`).
/// 3. Atomically prunes terminal messages (`acked` / `expired` / `failed`) older than 72 hours
///    across all 3 keyspaces and triggers `major_compact()` when any messages were pruned.
pub fn maintain_agent_messages(
    db: &Database,
    ks_msgs: &Keyspace,
    ks_inbox: &Keyspace,
    ks_corr: &Keyspace,
) -> Result<AgentMessageMaintenanceReport, StorageError> {
    let mut report = AgentMessageMaintenanceReport::default();
    let now_ms = now_epoch_ms();
    let now_utc = UtcDateTime::now();
    let now_rfc = now_utc.to_rfc3339();
    let cutoff_utc = now_utc.checked_add_secs(-AGENT_MSG_TERMINAL_RETENTION_SECS);
    let cutoff_ms = now_ms.saturating_sub(AGENT_MSG_TERMINAL_RETENTION_MS);

    let all_msgs = decode_ks_all::<QueuedAgentMessage>(ks_msgs)?;
    let mut batch = db.batch();
    let mut has_writes = false;

    for mut msg in all_msgs {
        if matches!(msg.status.as_str(), "pending" | "delivered")
            && msg.expires_at_ms.is_some_and(|exp| exp <= now_ms)
        {
            msg.status = "expired".to_string();
            msg.delivery_lease_expires_at_ms = None;
            msg.updated_at = now_rfc.clone();
            batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
            batch.insert(
                ks_inbox,
                inbox_key(&msg.to_target_slug, &msg.msg_id),
                inbox_val(&msg.status, &msg.msg_id),
            );
            has_writes = true;
            report.expired += 1;
        } else if msg.status == "delivered"
            && msg
                .delivery_lease_expires_at_ms
                .is_some_and(|exp| exp <= now_ms)
        {
            msg.delivery_lease_expires_at_ms = None;
            if msg.attempts >= msg.max_attempts {
                msg.status = "failed".to_string();
                msg.last_error = Some(format!(
                    "delivery lease expired after {}/{} attempts",
                    msg.attempts, msg.max_attempts
                ));
                report.failed_max_attempts += 1;
            } else {
                let shift = msg.attempts.saturating_sub(1).min(8);
                let delay_ms = (5_000u64.saturating_mul(1u64 << shift)).min(300_000);
                msg.status = "pending".to_string();
                msg.next_attempt_at_ms = now_ms.saturating_add(delay_ms as i64);
                report.reclaimed_leases += 1;
            }
            msg.updated_at = now_rfc.clone();
            batch.insert(ks_msgs, &msg.msg_id, serde_json::to_vec(&msg)?);
            batch.insert(
                ks_inbox,
                inbox_key(&msg.to_target_slug, &msg.msg_id),
                inbox_val(&msg.status, &msg.msg_id),
            );
            has_writes = true;
        } else if matches!(msg.status.as_str(), "acked" | "expired" | "failed") {
            let is_stale = match (UtcDateTime::parse_rfc3339(&msg.updated_at), cutoff_utc) {
                (Some(ts), Some(cutoff)) => ts <= cutoff,
                _ => msg.created_at_ms <= cutoff_ms,
            };
            if is_stale {
                batch.remove(ks_msgs, &msg.msg_id);
                batch.remove(ks_inbox, inbox_key(&msg.to_target_slug, &msg.msg_id));
                if let Some(ref cid) = msg.correlation_id {
                    batch.remove(ks_corr, corr_key(cid, msg.created_at_ms, &msg.msg_id));
                }
                has_writes = true;
                report.pruned_terminal += 1;
            }
        }
    }

    if has_writes {
        batch.commit()?;
    }

    if report.pruned_terminal > 0 {
        if ks_msgs.table_count() > 0 {
            let _ = ks_msgs.major_compact();
        }
        if ks_inbox.table_count() > 0 {
            let _ = ks_inbox.major_compact();
        }
        if ks_corr.table_count() > 0 {
            let _ = ks_corr.major_compact();
        }
    }

    Ok(report)
}
