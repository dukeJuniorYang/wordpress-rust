//! 站点时区换算：后台「定时发布」按站点本地时间录入，入库统一存 UTC。
//!
//! 口径（2027-01-02 决策，见 `docs/16`）：编辑者按**站点本地时间**填写定时时刻，
//! 入库前减去站点偏移换算成 UTC，同时写 `post_date` 与 `post_date_gmt`；
//! 到期判定（`publish_due_future_posts`）也用 UTC 字符串比较，`YYYY-MM-DD HH:MM:SS`
//! 字典序即时间序。偏移取自站点设置 `gmt_offset`（小时，允许半小时步长）。
//!
//! 这里只做纯字符串 ↔ 时间换算，不碰数据库、不读环境变量，便于单测。

use chrono::NaiveDateTime;

/// 入库/比较统一使用的 UTC 时间格式（与 `repo::chrono_now_string()` 一致）。
const UTC_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// 允许的输入格式：`datetime-local` 控件给 `YYYY-MM-DDTHH:MM`，
/// 脚本/API 调用方习惯 `YYYY-MM-DD HH:MM[:SS]`。
const LOCAL_FORMATS: [&str; 4] = [
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M",
];

/// 把站点设置里的小时偏移（`gmt_offset`，如 `8.0`、`5.5`）换算成分钟。
pub fn offset_minutes(gmt_offset_hours: f64) -> i32 {
    (gmt_offset_hours * 60.0).round() as i32
}

/// 解析站点本地时间输入；支持 `T` / 空格分隔与带秒 / 不带秒四种写法。
pub fn parse_local(input: &str) -> Option<NaiveDateTime> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    LOCAL_FORMATS
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(trimmed, format).ok())
}

/// 本地时间输入 → UTC 入库字符串；无法解析时返回 `None`。
pub fn local_to_utc(input: &str, offset_minutes: i32) -> Option<String> {
    let local = parse_local(input)?;
    let utc = local - chrono::Duration::minutes(i64::from(offset_minutes));
    Some(utc.format(UTC_FORMAT).to_string())
}

/// UTC 入库字符串 → 站点本地时间（同 `UTC_FORMAT` 形态），用于编辑页回显。
/// 无法解析时原样返回，避免把回显搞成空值。
pub fn utc_to_local(utc: &str, offset_minutes: i32) -> String {
    match NaiveDateTime::parse_from_str(utc.trim(), UTC_FORMAT) {
        Ok(value) => (value + chrono::Duration::minutes(i64::from(offset_minutes)))
            .format(UTC_FORMAT)
            .to_string(),
        Err(_) => utc.to_string(),
    }
}

/// UTC 入库字符串 → `<input type="datetime-local">` 需要的 `YYYY-MM-DDTHH:MM` 形态。
pub fn utc_to_local_input(utc: &str, offset_minutes: i32) -> String {
    let local = utc_to_local(utc, offset_minutes);
    match NaiveDateTime::parse_from_str(local.trim(), UTC_FORMAT) {
        Ok(value) => value.format("%Y-%m-%dT%H:%M").to_string(),
        Err(_) => local.replace(' ', "T"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_hours_convert_to_minutes() {
        assert_eq!(offset_minutes(8.0), 480);
        assert_eq!(offset_minutes(5.5), 330);
        assert_eq!(offset_minutes(-4.0), -240);
        assert_eq!(offset_minutes(0.0), 0);
    }

    #[test]
    fn local_input_forms_are_accepted() {
        for input in [
            "2027-03-01T09:30",
            "2027-03-01T09:30:00",
            "2027-03-01 09:30",
            "2027-03-01 09:30:00",
            " 2027-03-01 09:30 ",
        ] {
            assert_eq!(
                local_to_utc(input, 480).as_deref(),
                Some("2027-03-01 01:30:00"),
                "输入 {input} 应换算为 UTC 01:30"
            );
        }
        assert_eq!(local_to_utc("", 480), None);
        assert_eq!(local_to_utc("2027/03/01 09:30", 480), None);
        assert_eq!(local_to_utc("2027-03-01", 480), None);
    }

    #[test]
    fn conversion_round_trips_across_day_boundary() {
        // 本地 07:00 对应 UTC 前一日 23:00，回显要能还原本地值。
        let utc = local_to_utc("2027-03-01 07:00", 480).expect("换算失败");
        assert_eq!(utc, "2027-02-28 23:00:00");
        assert_eq!(utc_to_local(&utc, 480), "2027-03-01 07:00:00");
        assert_eq!(utc_to_local_input(&utc, 480), "2027-03-01T07:00");
    }

    #[test]
    fn half_hour_offset_is_supported() {
        assert_eq!(
            local_to_utc("2027-03-01 09:30", 330).as_deref(),
            Some("2027-03-01 04:00:00")
        );
        assert_eq!(
            utc_to_local("2027-03-01 04:00:00", 330),
            "2027-03-01 09:30:00"
        );
    }

    #[test]
    fn unparsable_utc_is_returned_verbatim() {
        assert_eq!(utc_to_local("", 480), "");
        assert_eq!(
            utc_to_local("2027-03-01T07:00:00", 480),
            "2027-03-01T07:00:00"
        );
    }
}
