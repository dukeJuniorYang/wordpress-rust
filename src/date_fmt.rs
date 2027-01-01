//! 按 WordPress 日期/时间格式串渲染**站点本地时间**。
//!
//! 数据库 `post_date` / `post_modified` / `comment_date` 存的是 UTC（写侧统一取
//! `chrono_now_string()`，定时发布也按站点 `gmt_offset` 换算后入库）；展示侧与 WP 一致，
//! 要给出站点本地时间，因此这里先按偏移换算再套格式串。偏移取自站点设置 `gmt_offset`，
//! 由调用方以分钟传入，本模块不读数据库。
//!
//! 解析失败时回退原始字符串，避免把异常数据渲染成空值。

use chrono::{Datelike, Duration, NaiveDateTime, Timelike};

const MONTH_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// 解析 `YYYY-MM-DD HH:MM:SS`（UTC 入库形态）。
fn parse_date(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M:%S").ok()
}

/// UTC 入库字符串 → 站点本地时间（同 `YYYY-MM-DD HH:MM:SS` 形态）；解析失败原样返回。
///
/// 后台列表/修订这类只展示原值的位置用它，保证页面上的时间始终是站点本地时间。
pub fn to_local(date_utc: &str, offset_minutes: i32) -> String {
    match parse_date(date_utc) {
        Some(dt) => (dt + Duration::minutes(i64::from(offset_minutes)))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        None => date_utc.to_string(),
    }
}

/// 按 WP 单个格式字符取值。
fn render_token(dt: &NaiveDateTime, token: char) -> String {
    match token {
        'Y' => format!("{:04}", dt.year()),
        'm' => format!("{:02}", dt.month()),
        'n' => format!("{}", dt.month()),
        'd' => format!("{:02}", dt.day()),
        'j' => format!("{}", dt.day()),
        'F' => MONTH_FULL[dt.month() as usize - 1].to_string(),
        'M' => MONTH_SHORT[dt.month() as usize - 1].to_string(),
        'H' => format!("{:02}", dt.hour()),
        'g' => format!("{}", dt.hour12().1),
        'i' => format!("{:02}", dt.minute()),
        's' => format!("{:02}", dt.second()),
        'a' => {
            if dt.hour12().0 {
                "pm".to_string()
            } else {
                "am".to_string()
            }
        }
        'A' => {
            if dt.hour12().0 {
                "PM".to_string()
            } else {
                "AM".to_string()
            }
        }
        other => other.to_string(),
    }
}

/// 按 WP 格式串渲染一段日期或时间。
fn render_format(dt: &NaiveDateTime, format: &str) -> String {
    format.chars().map(|c| render_token(dt, c)).collect()
}

/// 渲染列表/详情展示用的“日期 + 时间”（站点本地时间）。
///
/// `offset_minutes` 为站点时区偏移分钟数；`date_format` / `time_format` 取自站点选项；
/// 解析失败原样返回 `date_utc`。
pub fn format_datetime(
    date_utc: &str,
    offset_minutes: i32,
    date_format: &str,
    time_format: &str,
) -> String {
    let Some(dt) = parse_date(date_utc) else {
        return date_utc.to_string();
    };
    let local = dt + Duration::minutes(i64::from(offset_minutes));
    let date_part = render_format(&local, date_format);
    let time_part = render_format(&local, time_format);
    format!("{date_part} {time_part}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_common_wp_formats() {
        let dt = "2026-01-03 10:05:09";
        assert_eq!(format_datetime(dt, 0, "Y-m-d", "H:i"), "2026-01-03 10:05");
        assert_eq!(
            format_datetime(dt, 0, "F j, Y", "g:i a"),
            "January 3, 2026 10:05 am"
        );
    }

    #[test]
    fn renders_pm_and_short_month() {
        let dt = "2026-12-09 15:42:07";
        assert_eq!(
            format_datetime(dt, 0, "M j, Y", "g:i A"),
            "Dec 9, 2026 3:42 PM"
        );
    }

    #[test]
    fn shifts_to_site_local_time_before_rendering() {
        // 入库 02:05 UTC、站点 +8 应展示 10:05；跨日场景要顺带把日期推到次日。
        assert_eq!(
            format_datetime("2026-01-03 02:05:09", 480, "Y-m-d", "H:i"),
            "2026-01-03 10:05"
        );
        assert_eq!(
            format_datetime("2026-12-31 20:00:00", 480, "Y-m-d", "H:i"),
            "2027-01-01 04:00"
        );
        assert_eq!(to_local("2026-12-31 20:00:00", 480), "2027-01-01 04:00:00");
        assert_eq!(to_local("2026-12-31 20:00:00", 0), "2026-12-31 20:00:00");
        assert_eq!(to_local("not-a-date", 480), "not-a-date");
    }

    #[test]
    fn falls_back_on_invalid_date() {
        assert_eq!(
            format_datetime("not-a-date", 480, "Y-m-d", "H:i"),
            "not-a-date"
        );
    }
}
