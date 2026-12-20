use fjall::Keyspace;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::StorageError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronSchedule {
    pub schedule_id: String,
    pub name: String,
    pub bundle_id: String,
    pub bundle_version: Option<String>,
    pub cron_expr: String,
    pub enabled: bool,
    pub inputs: Value,
    pub harness_override: Option<String>,
    pub last_run_at: Option<String>,
    pub last_run_id: Option<String>,
    pub next_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronScheduleInput {
    #[serde(default)]
    pub schedule_id: Option<String>,
    pub name: String,
    pub bundle_id: String,
    #[serde(default)]
    pub bundle_version: Option<String>,
    pub cron_expr: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub inputs: Value,
    #[serde(default)]
    pub harness_override: Option<String>,
}

/// Pure-Rust 5-field standard cron parser (`minute hour dom month dow`, UTC).
/// Supports `*`, `*/n`, `a`, `a-b`, `a-b/n`, and comma-separated lists.
#[derive(Debug, Clone)]
pub struct ParsedCron {
    minutes: Vec<bool>, // 0..=59
    hours: Vec<bool>,   // 0..=23
    doms: Vec<bool>,    // 1..=31
    months: Vec<bool>,  // 1..=12
    dows: Vec<bool>,    // 0..=6 (0 = Sun)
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
        Ok(Self {
            minutes: parse_field(parts[0], 0, 59)?,
            hours: parse_field(parts[1], 0, 23)?,
            doms: parse_field(parts[2], 1, 31)?,
            months: parse_field(parts[3], 1, 12)?,
            dows: parse_field_dow(parts[4])?,
        })
    }

    pub fn matches(&self, dt: UtcDateTime) -> bool {
        let min = dt.minute() as usize;
        let hour = dt.hour() as usize;
        let dom = dt.day() as usize;
        let month = dt.month() as usize;
        let dow = dt.weekday_from_sunday() as usize;
        self.minutes.get(min).copied().unwrap_or(false)
            && self.hours.get(hour).copied().unwrap_or(false)
            && self.doms.get(dom).copied().unwrap_or(false)
            && self.months.get(month).copied().unwrap_or(false)
            && self.dows.get(dow).copied().unwrap_or(false)
    }

    /// Computes the next UTC minute strictly after `after` matching this cron expression (up to 366 days).
    pub fn next_after(&self, after: UtcDateTime) -> Option<UtcDateTime> {
        let mut cand = after.start_of_minute().checked_add_secs(60)?;
        let limit = cand.checked_add_days(366)?;
        while cand <= limit {
            if !self.months[cand.month() as usize] {
                cand = cand.checked_add_days(1)?.with_hms(0, 0, 0)?;
                continue;
            }
            if !self.doms[cand.day() as usize] || !self.dows[cand.weekday_from_sunday() as usize] {
                cand = cand.checked_add_days(1)?.with_hms(0, 0, 0)?;
                continue;
            }
            if !self.hours[cand.hour() as usize] {
                let advanced = cand.checked_add_secs(3600)?;
                cand = advanced.with_hms(advanced.hour(), 0, 0)?;
                continue;
            }
            if self.minutes[cand.minute() as usize] {
                return Some(cand);
            }
            cand = cand.checked_add_secs(60)?;
        }
        None
    }
}

fn parse_field(field: &str, min: usize, max: usize) -> Result<Vec<bool>, String> {
    let mut mask = vec![false; max + 1];
    for part in field.split(',') {
        let part = part.trim();
        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let s: usize = rhs
                .parse()
                .map_err(|_| format!("invalid cron step '{rhs}'"))?;
            if s == 0 {
                return Err("cron step cannot be 0".into());
            }
            (lhs, s)
        } else {
            (part, 1usize)
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let sa: usize = a.parse().map_err(|_| format!("invalid cron value '{a}'"))?;
            let sb: usize = b.parse().map_err(|_| format!("invalid cron value '{b}'"))?;
            if sa < min || sb > max || sa > sb {
                return Err(format!("cron range '{range_part}' out of bounds {min}..={max}"));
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
        if step > max {
            return Err(format!("cron step '{step}' exceeds field maximum {max}"));
        }
        let mut cur = start;
        while cur <= end {
            mask[cur] = true;
            cur = cur.saturating_add(step);
            if cur == usize::MAX {
                break;
            }
        }
    }
    if !mask.iter().any(|&b| b) {
        return Err(format!("cron field '{field}' matched no values"));
    }
    Ok(mask)
}

fn parse_field_dow(field: &str) -> Result<Vec<bool>, String> {
    // Allow 7 as alias for Sunday (0)
    let raw = parse_field(field, 0, 7)?;
    let mut out = vec![false; 7];
    for i in 0..7 {
        out[i] = raw[i];
    }
    if raw[7] {
        out[0] = true;
    }
    Ok(out)
}

fn rfc3339_secs(dt: UtcDateTime) -> String {
    dt.to_rfc3339()
}

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

fn read_schedule(ks: &Keyspace, schedule_id: &str) -> Result<Option<CronSchedule>, StorageError> {
    match ks.get(schedule_id)? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

fn write_schedule(ks: &Keyspace, sch: &CronSchedule) -> Result<(), StorageError> {
    ks.insert(&sch.schedule_id, serde_json::to_vec(sch)?)?;
    Ok(())
}

pub fn upsert_schedule_ks(
    ks: &Keyspace,
    mut input: CronScheduleInput,
) -> Result<CronSchedule, StorageError> {
    input.name = input.name.trim().to_string();
    input.bundle_id = input.bundle_id.trim().to_string();
    input.cron_expr = input.cron_expr.trim().to_string();
    if input.name.is_empty() || input.bundle_id.is_empty() {
        return Err(StorageError::Conflict(
            "schedule name and bundle_id cannot be empty".into(),
        ));
    }
    let parsed = ParsedCron::parse(&input.cron_expr).map_err(StorageError::Conflict)?;
    let next_run = parsed.next_after(UtcDateTime::now()).map(rfc3339_secs);
    let inputs_val = if input.inputs.is_object() {
        input.inputs
    } else {
        serde_json::json!({})
    };
    let ts = now_rfc3339();
    let sid = input
        .schedule_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("sch_{}", Uuid::now_v7().simple()));

    let sch = if let Some(mut cur) = read_schedule(ks, &sid)? {
        cur.name = input.name;
        cur.bundle_id = input.bundle_id;
        cur.bundle_version = input.bundle_version;
        cur.cron_expr = input.cron_expr;
        cur.enabled = input.enabled;
        cur.inputs = inputs_val;
        cur.harness_override = input.harness_override;
        cur.next_run_at = next_run;
        cur.updated_at = ts;
        cur
    } else {
        CronSchedule {
            schedule_id: sid.clone(),
            name: input.name,
            bundle_id: input.bundle_id,
            bundle_version: input.bundle_version,
            cron_expr: input.cron_expr,
            enabled: input.enabled,
            inputs: inputs_val,
            harness_override: input.harness_override,
            last_run_at: None,
            last_run_id: None,
            next_run_at: next_run,
            created_at: ts.clone(),
            updated_at: ts,
        }
    };
    write_schedule(ks, &sch)?;
    Ok(sch)
}

pub fn get_schedule_ks(ks: &Keyspace, schedule_id: &str) -> Result<CronSchedule, StorageError> {
    read_schedule(ks, schedule_id)?
        .ok_or_else(|| StorageError::NotFound(format!("schedule '{schedule_id}'")))
}

pub fn list_schedules_ks(ks: &Keyspace) -> Result<Vec<CronSchedule>, StorageError> {
    let mut out = Vec::new();
    for guard in ks.iter() {
        let val = guard.value()?;
        if let Ok(sch) = serde_json::from_slice::<CronSchedule>(&val) {
            out.push(sch);
        }
    }
    out.sort_by(|a, b| {
        b.enabled
            .cmp(&a.enabled)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    Ok(out)
}

pub fn set_schedule_enabled_ks(
    ks: &Keyspace,
    schedule_id: &str,
    enabled: bool,
) -> Result<CronSchedule, StorageError> {
    let mut cur = get_schedule_ks(ks, schedule_id)?;
    if enabled {
        cur.next_run_at = ParsedCron::parse(&cur.cron_expr)
            .ok()
            .and_then(|p| p.next_after(UtcDateTime::now()))
            .map(rfc3339_secs);
    }
    cur.enabled = enabled;
    cur.updated_at = now_rfc3339();
    write_schedule(ks, &cur)?;
    Ok(cur)
}

pub fn delete_schedule_ks(ks: &Keyspace, schedule_id: &str) -> Result<bool, StorageError> {
    if !ks.contains_key(schedule_id)? {
        return Ok(false);
    }
    ks.remove(schedule_id)?;
    Ok(true)
}

pub fn list_due_schedules_ks(
    ks: &Keyspace,
    now: UtcDateTime,
) -> Result<Vec<CronSchedule>, StorageError> {
    let now_s = rfc3339_secs(now);
    let mut out = Vec::new();
    for guard in ks.iter() {
        let val = guard.value()?;
        if let Ok(sch) = serde_json::from_slice::<CronSchedule>(&val)
            && sch.enabled
            && sch.next_run_at.as_deref().is_some_and(|n| n <= now_s.as_str())
        {
            out.push(sch);
        }
    }
    out.sort_by(|a, b| a.next_run_at.cmp(&b.next_run_at));
    Ok(out)
}

pub fn mark_schedule_triggered_ks(
    ks: &Keyspace,
    schedule_id: &str,
    run_id: &str,
    now: UtcDateTime,
) -> Result<(), StorageError> {
    let mut cur = get_schedule_ks(ks, schedule_id)?;
    let next_run = ParsedCron::parse(&cur.cron_expr)
        .ok()
        .and_then(|p| p.next_after(now))
        .map(rfc3339_secs);
    let now_s = rfc3339_secs(now);
    cur.last_run_at = Some(now_s.clone());
    cur.last_run_id = Some(run_id.to_string());
    cur.next_run_at = next_run;
    cur.updated_at = now_s;
    write_schedule(ks, &cur)?;
    Ok(())
}

/// Advances `next_run_at` to the next cron slot without changing `last_run_id`
/// (prevents overlapping spawns or hot-loop retries on failed bundle starts).
pub fn advance_schedule_next_run_ks(
    ks: &Keyspace,
    schedule_id: &str,
    now: UtcDateTime,
) -> Result<(), StorageError> {
    let mut cur = get_schedule_ks(ks, schedule_id)?;
    cur.next_run_at = ParsedCron::parse(&cur.cron_expr)
        .ok()
        .and_then(|p| p.next_after(now))
        .map(rfc3339_secs);
    cur.updated_at = rfc3339_secs(now);
    write_schedule(ks, &cur)?;
    Ok(())
}
