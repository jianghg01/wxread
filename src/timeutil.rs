//! 时间解析与格式化（本地时区）

use anyhow::{bail, Result};
use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone, Timelike};

/// 支持 YYYY-MM-DD / YYYY-MM-DD HH:MM / YYYY-MM-DD HH:MM:SS
pub fn parse_time(s: &str, is_end: bool) -> Result<Option<i64>> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let ndt = if let Ok(d) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
        d
    } else if let Ok(d) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M") {
        if is_end {
            d.with_second(59).unwrap_or(d)
        } else {
            d
        }
    } else if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        if is_end {
            d.and_hms_opt(23, 59, 59).unwrap()
        } else {
            d.and_hms_opt(0, 0, 0).unwrap()
        }
    } else {
        bail!(
            "时间格式无效: {}（支持 YYYY-MM-DD / YYYY-MM-DD HH:MM / YYYY-MM-DD HH:MM:SS）",
            t
        );
    };
    let ts = Local
        .from_local_datetime(&ndt)
        .earliest()
        .map(|dt| dt.timestamp());
    Ok(ts)
}

pub fn parse_range(start: &str, end: &str) -> Result<(Option<i64>, Option<i64>)> {
    let s = parse_time(start, false)?;
    let e = parse_time(end, true)?;
    if let (Some(a), Some(b)) = (s, e) {
        if a > b {
            bail!("start 不能晚于 end");
        }
    }
    Ok((s, e))
}

pub fn fmt_time(ts: i64, fmt: &str) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format(fmt).to_string())
        .unwrap_or_else(|| ts.to_string())
}

pub fn fmt_minute(ts: i64) -> String {
    fmt_time(ts, "%Y-%m-%d %H:%M")
}

pub fn fmt_short(ts: i64) -> String {
    fmt_time(ts, "%m-%d %H:%M")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        assert!(parse_time("2026-12-30", false).unwrap().is_some());
        assert!(parse_time("2026-12-30 13:45", true).unwrap().unwrap() % 60 == 59);
        assert!(parse_time("", false).unwrap().is_none());
        assert!(parse_time("bad", false).is_err());
    }
}
