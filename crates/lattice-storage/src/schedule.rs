use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use rusqlite::{Connection, OptionalExtension, params};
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

    pub fn matches(&self, dt: DateTime<Utc>) -> bool {
        let min = dt.minute() as usize;
        let hour = dt.hour() as usize;
        let dom = dt.day() as usize;
        let month = dt.month() as usize;
        let dow = dt.weekday().num_days_from_sunday() as usize;
        self.minutes.get(min).copied().unwrap_or(false)
            && self.hours.get(hour).copied().unwrap_or(false)
            && self.doms.get(dom).copied().unwrap_or(false)
            && self.months.get(month).copied().unwrap_or(false)
            && self.dows.get(dow).copied().unwrap_or(false)
    }

    /// Computes the next UTC minute strictly after `after` matching this cron expression (up to 366 days).
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut cand = after
            .with_second(0)?
            .with_nanosecond(0)?
            + Duration::minutes(1);
        let limit = cand + Duration::days(366);
        while cand <= limit {
            if !self.months[cand.month() as usize] {
                cand += Duration::days(1);
                cand = cand.with_hour(0)?.with_minute(0)?;
                continue;
            }
            if !self.doms[cand.day() as usize]
                || !self.dows[cand.weekday().num_days_from_sunday() as usize]
            {
                cand += Duration::days(1);
                cand = cand.with_hour(0)?.with_minute(0)?;
                continue;
            }
            if !self.hours[cand.hour() as usize] {
                cand += Duration::hours(1);
                cand = cand.with_minute(0)?;
                continue;
            }
            if self.minutes[cand.minute() as usize] {
                return Some(cand);
            }
            cand += Duration::minutes(1);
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
        let mut cur = start;
        while cur <= end {
            mask[cur] = true;
            cur += step;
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

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn row_to_schedule(r: &rusqlite::Row<'_>) -> rusqlite::Result<CronSchedule> {
    let inputs_str: String = r.get(6)?;
    let inputs: Value = serde_json::from_str(&inputs_str).unwrap_or_else(|_| serde_json::json!({}));
    Ok(CronSchedule {
        schedule_id: r.get(0)?,
        name: r.get(1)?,
        bundle_id: r.get(2)?,
        bundle_version: r.get(3)?,
        cron_expr: r.get(4)?,
        enabled: r.get::<_, i64>(5)? != 0,
        inputs,
        harness_override: r.get(7)?,
        last_run_at: r.get(8)?,
        last_run_id: r.get(9)?,
        next_run_at: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

pub fn upsert_schedule_conn(
    conn: &Connection,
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
    let next_run = parsed
        .next_after(Utc::now())
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let inputs_val = if input.inputs.is_object() {
        input.inputs
    } else {
        serde_json::json!({})
    };
    let inputs_json = serde_json::to_string(&inputs_val)?;
    let ts = now_rfc3339();

    let sid = input
        .schedule_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("sch_{}", Uuid::now_v7().simple()));

    let exists: Option<String> = conn
        .query_row(
            "SELECT schedule_id FROM cron_schedules WHERE schedule_id = ?1",
            params![sid],
            |r| r.get(0),
        )
        .optional()?;

    if exists.is_some() {
        conn.execute(
            "UPDATE cron_schedules
             SET name = ?2, bundle_id = ?3, bundle_version = ?4, cron_expr = ?5,
                 enabled = ?6, inputs_json = ?7, harness_override = ?8,
                 next_run_at = ?9, updated_at = ?10
             WHERE schedule_id = ?1",
            params![
                sid,
                input.name,
                input.bundle_id,
                input.bundle_version,
                input.cron_expr,
                if input.enabled { 1i64 } else { 0i64 },
                inputs_json,
                input.harness_override,
                next_run,
                ts,
            ],
        )?;
    } else {
        conn.execute(
            "INSERT INTO cron_schedules
             (schedule_id, name, bundle_id, bundle_version, cron_expr, enabled, inputs_json,
              harness_override, last_run_at, last_run_id, next_run_at, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULL,NULL,?9,?10,?10)",
            params![
                sid,
                input.name,
                input.bundle_id,
                input.bundle_version,
                input.cron_expr,
                if input.enabled { 1i64 } else { 0i64 },
                inputs_json,
                input.harness_override,
                next_run,
                ts,
            ],
        )?;
    }
    get_schedule_conn(conn, &sid)
}

pub fn get_schedule_conn(conn: &Connection, schedule_id: &str) -> Result<CronSchedule, StorageError> {
    conn.query_row(
        "SELECT schedule_id, name, bundle_id, bundle_version, cron_expr, enabled, inputs_json,
                harness_override, last_run_at, last_run_id, next_run_at, created_at, updated_at
         FROM cron_schedules WHERE schedule_id = ?1",
        params![schedule_id],
        row_to_schedule,
    )
    .optional()?
    .ok_or_else(|| StorageError::NotFound(format!("schedule '{schedule_id}'")))
}

pub fn list_schedules_conn(conn: &Connection) -> Result<Vec<CronSchedule>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT schedule_id, name, bundle_id, bundle_version, cron_expr, enabled, inputs_json,
                harness_override, last_run_at, last_run_id, next_run_at, created_at, updated_at
         FROM cron_schedules ORDER BY enabled DESC, created_at DESC",
    )?;
    let rows = stmt.query_map([], row_to_schedule)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn set_schedule_enabled_conn(
    conn: &Connection,
    schedule_id: &str,
    enabled: bool,
) -> Result<CronSchedule, StorageError> {
    let cur = get_schedule_conn(conn, schedule_id)?;
    let next_run = if enabled {
        ParsedCron::parse(&cur.cron_expr)
            .ok()
            .and_then(|p| p.next_after(Utc::now()))
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    } else {
        cur.next_run_at
    };
    conn.execute(
        "UPDATE cron_schedules SET enabled = ?2, next_run_at = ?3, updated_at = ?4 WHERE schedule_id = ?1",
        params![
            schedule_id,
            if enabled { 1i64 } else { 0i64 },
            next_run,
            now_rfc3339(),
        ],
    )?;
    get_schedule_conn(conn, schedule_id)
}

pub fn delete_schedule_conn(conn: &Connection, schedule_id: &str) -> Result<bool, StorageError> {
    let changed = conn.execute(
        "DELETE FROM cron_schedules WHERE schedule_id = ?1",
        params![schedule_id],
    )?;
    Ok(changed > 0)
}

pub fn list_due_schedules_conn(
    conn: &Connection,
    now: DateTime<Utc>,
) -> Result<Vec<CronSchedule>, StorageError> {
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut stmt = conn.prepare(
        "SELECT schedule_id, name, bundle_id, bundle_version, cron_expr, enabled, inputs_json,
                harness_override, last_run_at, last_run_id, next_run_at, created_at, updated_at
         FROM cron_schedules
         WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
         ORDER BY next_run_at ASC",
    )?;
    let rows = stmt.query_map(params![now_s], row_to_schedule)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn mark_schedule_triggered_conn(
    conn: &Connection,
    schedule_id: &str,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let cur = get_schedule_conn(conn, schedule_id)?;
    let next_run = ParsedCron::parse(&cur.cron_expr)
        .ok()
        .and_then(|p| p.next_after(now))
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    conn.execute(
        "UPDATE cron_schedules
         SET last_run_at = ?2, last_run_id = ?3, next_run_at = ?4, updated_at = ?2
         WHERE schedule_id = ?1",
        params![schedule_id, now_s, run_id, next_run],
    )?;
    Ok(())
}
