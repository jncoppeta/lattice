//! UTC clock for timestamps and cron. Std only: no chrono, time, or jiff.
//!
//! `time` 0.3 is maintained, but it depends on `deranged`, whose published
//! crate Depot rejects. `jiff` 1.0.1 is maintained and would add `jcore`,
//! `jiff-static`, `portable-atomic`, and `portable-atomic-util`. Lattice only
//! needs whole-second UTC, so this module is the clock.

use std::time::{SystemTime, UNIX_EPOCH};

/// Whole seconds since the Unix epoch, interpreted as UTC.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct UtcDateTime {
    secs: i64,
}

impl UtcDateTime {
    pub fn now() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_else(|err| -(err.duration().as_secs() as i64));
        Self { secs }
    }

    pub fn to_rfc3339(self) -> String {
        let (y, m, d, h, min, s) = self.parts();
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
    }

    /// `YYYYMMDDTHHMMSSZ`, used for migration backup filenames.
    pub fn to_compact(self) -> String {
        let (y, m, d, h, min, s) = self.parts();
        format!("{y:04}{m:02}{d:02}T{h:02}{min:02}{s:02}Z")
    }

    /// Accepts `YYYY-MM-DDTHH:MM:SS[.frac]Z` and numeric offsets.
    pub fn parse_rfc3339(input: &str) -> Option<Self> {
        let s = input.trim();
        let (date, rest) = s.split_once('T').or_else(|| s.split_once('t'))?;
        let mut date_parts = date.split('-');
        let year: i32 = date_parts.next()?.parse().ok()?;
        let month: u32 = date_parts.next()?.parse().ok()?;
        let day: u32 = date_parts.next()?.parse().ok()?;
        if date_parts.next().is_some() {
            return None;
        }
        let (time, offset) = split_offset(rest)?;
        let mut time_main = time;
        if let Some((head, _)) = time.split_once('.') {
            time_main = head;
        }
        let mut time_parts = time_main.split(':');
        let hour: u32 = time_parts.next()?.parse().ok()?;
        let minute: u32 = time_parts.next()?.parse().ok()?;
        let second: u32 = time_parts.next()?.parse().ok()?;
        if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let local = Self::from_ymd_hms(year, month, day, hour, minute, second)?;
        let shifted = local.secs.checked_sub(offset)?;
        Self::from_secs(shifted)
    }

    pub fn minute(self) -> u8 {
        self.parts().4 as u8
    }

    pub fn hour(self) -> u8 {
        self.parts().3 as u8
    }

    pub fn day(self) -> u8 {
        self.parts().2 as u8
    }

    pub fn month(self) -> u8 {
        self.parts().1 as u8
    }

    /// Sunday = 0, matching the cron `dow` field.
    pub fn weekday_from_sunday(self) -> u8 {
        let days = self.secs.div_euclid(86_400);
        (days + 4).rem_euclid(7) as u8
    }

    pub fn start_of_minute(self) -> Self {
        Self {
            secs: self.secs - (self.secs.rem_euclid(60)),
        }
    }

    pub fn checked_add_secs(self, secs: i64) -> Option<Self> {
        self.secs.checked_add(secs).and_then(Self::from_secs)
    }

    pub fn checked_add_days(self, days: i64) -> Option<Self> {
        self.checked_add_secs(days.checked_mul(86_400)?)
    }

    pub fn with_hms(self, hour: u8, minute: u8, second: u8) -> Option<Self> {
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        let (y, m, d, _, _, _) = self.parts();
        Self::from_ymd_hms(y, m, d, hour as u32, minute as u32, second as u32)
    }

    /// Whole hours from `earlier` to `self`, truncating toward zero.
    pub fn whole_hours_since(self, earlier: Self) -> i64 {
        let delta = self.secs as i128 - earlier.secs as i128;
        (delta / 3600) as i64
    }

    fn from_secs(secs: i64) -> Option<Self> {
        let days = secs.div_euclid(86_400);
        let (y, _, _) = civil_from_days(days);
        if (1..=9999).contains(&y) {
            Some(Self { secs })
        } else {
            None
        }
    }

    fn from_ymd_hms(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Option<Self> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        let days = days_from_civil(year, month, day);
        let (ry, rm, rd) = civil_from_days(days);
        if ry != year || rm != month || rd != day {
            return None;
        }
        let secs = days.checked_mul(86_400)?.checked_add(hour as i64 * 3600 + minute as i64 * 60 + second as i64)?;
        Some(Self { secs })
    }

    fn parts(self) -> (i32, u32, u32, u32, u32, u32) {
        let days = self.secs.div_euclid(86_400);
        let tod = self.secs.rem_euclid(86_400) as u32;
        let (y, m, d) = civil_from_days(days);
        (y, m, d, tod / 3600, (tod % 3600) / 60, tod % 60)
    }
}

/// Howard Hinnant's civil-from-days, public domain.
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

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month as u64 - 3 } else { month as u64 + 9 };
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn split_offset(rest: &str) -> Option<(&str, i64)> {
    if let Some(time) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        return Some((time, 0));
    }
    let split_at = rest.rfind(['+', '-'])?;
    if split_at == 0 {
        return None;
    }
    let (time, off) = rest.split_at(split_at);
    let sign: i64 = if off.starts_with('+') { 1 } else { -1 };
    let off = &off[1..];
    let (hh, mm) = off.split_once(':')?;
    let hours: i64 = hh.parse().ok()?;
    let mins: i64 = mm.parse().ok()?;
    if hours > 23 || mins > 59 {
        return None;
    }
    Some((time, sign * (hours * 3600 + mins * 60)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_is_thursday_and_roundtrips() {
        let epoch = UtcDateTime::parse_rfc3339("1970-01-01T00:00:00Z").unwrap();
        assert_eq!(epoch.to_rfc3339(), "1970-01-01T00:00:00Z");
        assert_eq!(epoch.weekday_from_sunday(), 4);
        assert_eq!(epoch.to_compact(), "19700101T000000Z");
    }

    #[test]
    fn leap_day_and_offsets() {
        let feb28 = UtcDateTime::parse_rfc3339("2024-02-28T12:00:00Z").unwrap();
        let feb29 = feb28.checked_add_days(1).unwrap();
        assert_eq!(feb29.to_rfc3339(), "2024-02-29T12:00:00Z");
        assert_eq!(
            feb29.checked_add_days(1).unwrap().to_rfc3339(),
            "2024-03-01T12:00:00Z"
        );
        let not_leap = UtcDateTime::parse_rfc3339("2023-02-28T00:00:00Z").unwrap();
        assert_eq!(
            not_leap.checked_add_days(1).unwrap().to_rfc3339(),
            "2023-03-01T00:00:00Z"
        );
        assert!(UtcDateTime::parse_rfc3339("2023-02-29T00:00:00Z").is_none());
        let shifted = UtcDateTime::parse_rfc3339("2024-01-01T00:00:00-05:00").unwrap();
        assert_eq!(shifted.to_rfc3339(), "2024-01-01T05:00:00Z");
        let frac = UtcDateTime::parse_rfc3339("2024-01-01T00:00:00.9Z").unwrap();
        assert_eq!(frac.to_rfc3339(), "2024-01-01T00:00:00Z");
    }

    #[test]
    fn known_weekdays_and_hours() {
        // 2000-01-01 was a Saturday.
        let y2k = UtcDateTime::parse_rfc3339("2000-01-01T00:00:00Z").unwrap();
        assert_eq!(y2k.weekday_from_sunday(), 6);
        let later = UtcDateTime::parse_rfc3339("2000-01-01T03:30:00Z").unwrap();
        assert_eq!(later.whole_hours_since(y2k), 3);
        assert_eq!(y2k.whole_hours_since(later), -3);
    }
}
