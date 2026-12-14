//! 日期解析与时间区间
//!
//! 这些函数原本在 `commands::stats` / `commands::compare` / `commands::trend` /
//! `commands::report` 里各抄了一份，MCP 工具也要用同一套口径，统一收到这里。
//!
//! 区间一律用**半开区间** `[from, to)`，`to` 传"下一天 00:00"即可覆盖整天。

use chrono::{DateTime, Datelike, NaiveDate, Utc};

use crate::error::{FinanceError, Result};

/// 半开时间区间 `[from, to)`，两端都可能为空（表示不限）
pub type TimeRange = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// 解析月份字符串（YYYY-MM）
pub fn parse_month(month_str: &str) -> Result<(i32, u32)> {
    let parts: Vec<&str> = month_str.split('-').collect();
    if parts.len() != 2 {
        return Err(FinanceError::Parse(
            "月份格式错误，应为 YYYY-MM".to_string(),
        ));
    }

    let year: i32 = parts[0]
        .parse()
        .map_err(|_| FinanceError::Parse("年份格式错误".to_string()))?;
    let month: u32 = parts[1]
        .parse()
        .map_err(|_| FinanceError::Parse("月份格式错误".to_string()))?;

    if !(1..=12).contains(&month) {
        return Err(FinanceError::Parse("月份应在 1-12 之间".to_string()));
    }

    Ok((year, month))
}

/// 解析「日期 + 可选时间」，按本地时区解释，返回 UTC。
///
/// 支持 `YYYY-MM-DD`、`YYYY-MM-DD HH:MM`、`YYYY-MM-DD HH:MM:SS`（`T` 分隔也可以）。
/// 只给日期时按当天 12:00 解释，避免落进前一天或时区边界。
pub fn parse_local_datetime(raw: &str) -> Result<DateTime<Utc>> {
    use chrono::{Local, NaiveDateTime, TimeZone};

    let raw = raw.trim();
    let naive = if let Ok(dt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        dt
    } else if let Ok(dt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        dt
    } else if let Ok(dt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M") {
        dt
    } else if let Ok(dt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M") {
        dt
    } else if let Ok(d) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        d.and_hms_opt(12, 0, 0)
            .ok_or_else(|| FinanceError::Parse(format!("无效日期: {}", raw)))?
    } else {
        return Err(FinanceError::Parse(format!(
            "无法解析日期 '{}'，支持 2026-01-23 或 \"2026-01-23 11:02:49\"",
            raw
        )));
    };

    Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
        .ok_or_else(|| FinanceError::Parse(format!("本地时间无法确定: {}", raw)))
}

/// 解析日期字符串（YYYY-MM-DD）
pub fn parse_date(date_str: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
        .map_err(|_| FinanceError::Parse(format!("日期格式错误：'{}'，应为 YYYY-MM-DD", date_str)))
}

fn at_midnight(date: NaiveDate) -> Result<DateTime<Utc>> {
    date.and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc())
        .ok_or_else(|| FinanceError::Parse("无效的日期".to_string()))
}

/// 月份 → 半开区间 `[本月 1 日, 下月 1 日)`
pub fn month_bounds(year: i32, month: u32) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    let start = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| FinanceError::Parse("无效的月份".to_string()))?;
    let end = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .ok_or_else(|| FinanceError::Parse("无效的月份".to_string()))?;
    Ok((at_midnight(start)?, at_midnight(end)?))
}

/// 某一天 → 半开区间 `[当天 00:00, 次日 00:00)`
pub fn day_bounds(date: NaiveDate) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    let next = date
        .succ_opt()
        .ok_or_else(|| FinanceError::Parse("日期溢出".to_string()))?;
    Ok((at_midnight(date)?, at_midnight(next)?))
}

/// 把 `month` 或 `from`/`to` 归一成半开区间。
///
/// - 传 `month` 时忽略 `from`/`to`
/// - 传 `from` 时从那天 00:00 起
/// - 传 `to` 时覆盖到那天结束（次日 00:00 截止）
/// - 都不传返回 `(None, None)`，表示不限区间
pub fn resolve_range(
    month: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<TimeRange> {
    if let Some(month) = month {
        let (year, month) = parse_month(month)?;
        let (start, end) = month_bounds(year, month)?;
        return Ok((Some(start), Some(end)));
    }

    let start = match from {
        Some(s) => Some(at_midnight(parse_date(s)?)?),
        None => None,
    };
    let end = match to {
        Some(s) => {
            let date = parse_date(s)?;
            let next = date
                .succ_opt()
                .ok_or_else(|| FinanceError::Parse("日期溢出".to_string()))?;
            Some(at_midnight(next)?)
        }
        None => None,
    };

    if start.is_some() && end.is_some() && start >= end {
        return Err(FinanceError::Validation(
            "起始日期不能晚于结束日期".to_string(),
        ));
    }

    Ok((start, end))
}

/// 当前本地月份 → 半开区间
pub fn current_month_bounds() -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    let now = chrono::Local::now();
    month_bounds(now.year(), now.month())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_month() {
        assert_eq!(parse_month("2025-04").unwrap(), (2025, 4));
        assert!(parse_month("2025/04").is_err());
        assert!(parse_month("2025-13").is_err());
    }

    #[test]
    fn month_range_is_half_open() {
        let (start, end) = month_bounds(2025, 12).unwrap();
        assert_eq!(start.to_string(), "2025-12-01 00:00:00 UTC");
        assert_eq!(end.to_string(), "2026-01-01 00:00:00 UTC");
    }

    #[test]
    fn resolve_range_prefers_month() {
        let (start, end) = resolve_range(Some("2025-03"), Some("2020-01-01"), None).unwrap();
        assert_eq!(start.unwrap().to_string(), "2025-03-01 00:00:00 UTC");
        assert_eq!(end.unwrap().to_string(), "2025-04-01 00:00:00 UTC");
    }

    #[test]
    fn resolve_range_covers_whole_to_day() {
        let (start, end) = resolve_range(None, Some("2025-03-05"), Some("2025-03-07")).unwrap();
        assert_eq!(start.unwrap().to_string(), "2025-03-05 00:00:00 UTC");
        assert_eq!(end.unwrap().to_string(), "2025-03-08 00:00:00 UTC");
    }

    #[test]
    fn resolve_range_rejects_reversed() {
        assert!(resolve_range(None, Some("2025-03-09"), Some("2025-03-07")).is_err());
    }

    #[test]
    fn resolve_range_without_bounds() {
        let (start, end) = resolve_range(None, None, None).unwrap();
        assert!(start.is_none() && end.is_none());
    }
}
