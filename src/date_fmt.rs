//! 按 WordPress 日期/时间格式串渲染本地时间。
//!
//! 数据库 `post_date` 存的是站点本地时间（非 GMT）；WP 读取侧经
//! `mysql2date()` / `date_i18n()` 处理后，展示结果与 `post_date` 原值一致，
//! 因此这里直接按本地值做格式本地化渲染，不做 `post_date_gmt` → 本地时区换算，
//! 与 WP 口径一致（非待办项）。解析失败时回退原始字符串。

use chrono::{Datelike, NaiveDateTime, Timelike};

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

/// 解析 `YYYY-MM-DD HH:MM:SS` 本地时间。
fn parse_date(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M:%S").ok()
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

/// 渲染列表/详情展示用的“日期 + 时间”。
///
/// `date_format` / `time_format` 取自站点选项；解析失败原样返回 `date`。
pub fn format_datetime(date: &str, date_format: &str, time_format: &str) -> String {
    let Some(dt) = parse_date(date) else {
        return date.to_string();
    };
    let date_part = render_format(&dt, date_format);
    let time_part = render_format(&dt, time_format);
    format!("{date_part} {time_part}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_common_wp_formats() {
        let dt = "2026-01-03 10:05:09";
        assert_eq!(format_datetime(dt, "Y-m-d", "H:i"), "2026-01-03 10:05");
        assert_eq!(
            format_datetime(dt, "F j, Y", "g:i a"),
            "January 3, 2026 10:05 am"
        );
    }

    #[test]
    fn renders_pm_and_short_month() {
        let dt = "2026-12-09 15:42:07";
        assert_eq!(
            format_datetime(dt, "M j, Y", "g:i A"),
            "Dec 9, 2026 3:42 PM"
        );
    }

    #[test]
    fn falls_back_on_invalid_date() {
        assert_eq!(format_datetime("not-a-date", "Y-m-d", "H:i"), "not-a-date");
    }
}
