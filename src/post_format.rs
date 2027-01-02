//! 文章格式（`post_format`，G-21 / Q24 口径对齐）。
//!
//! WordPress 把文章格式实现为 `post_format` 分类法（taxonomy）：术语 slug 带固定前缀
//! `post-format-`，术语名由 `get_post_format_string()` 覆盖成「可读的翻译名」，`standard`
//! （标准）不是术语而是「没有术语」的等价物。本模块负责把这两种形态互相转换，
//! 并给出本项目的中文标签表（手写中文界面，不接 `.po` / `.mo`）。

/// 无格式（WP 的 `standard`）在 JSON / 展示层用的 slug。
pub const STANDARD: &str = "standard";

/// 术语 slug 的固定前缀（`wp_set_post_terms()` 里 `'post-format-' . $format`）。
pub const TERM_PREFIX: &str = "post-format-";

/// 九种格式，顺序对齐 `get_post_format_strings()`（不含 `standard`）。
pub const SLUGS: [&str; 9] = [
    "aside", "chat", "gallery", "link", "image", "quote", "status", "video", "audio",
];

/// `standard` + 九种格式的 (slug, 中文标签)，顺序对齐 `get_post_format_strings()`。
pub const STRINGS: [(&str, &str); 10] = [
    ("standard", "标准"),
    ("aside", "日志"),
    ("chat", "闲聊"),
    ("gallery", "相册"),
    ("link", "链接"),
    ("image", "图像"),
    ("quote", "引语"),
    ("status", "状态"),
    ("video", "视频"),
    ("audio", "音频"),
];

/// 格式 slug 的中文标签；未知 slug 回退空串（对齐 `get_post_format_string()` 的 `?? ''`）。
pub fn label(slug: &str) -> &'static str {
    STRINGS
        .iter()
        .find(|(candidate, _)| *candidate == slug)
        .map(|(_, label)| *label)
        .unwrap_or("")
}

/// 规范化用户输入，对齐 WP `sanitize_key()` + `set_post_format()`：
/// 小写、去空白、只留 `a-z0-9_-`；`standard` / 空串 / 未知 slug 一律落成 [`STANDARD`]。
pub fn normalize(value: &str) -> String {
    let key: String = value
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .collect();
    if key.is_empty() || key == STANDARD || !SLUGS.contains(&key.as_str()) {
        return STANDARD.to_string();
    }
    key
}

/// 格式 slug → `post_format` 术语 slug；`standard` 没有术语（返回空串）。
pub fn term_slug(slug: &str) -> String {
    let slug = normalize(slug);
    if slug == STANDARD {
        return String::new();
    }
    format!("{TERM_PREFIX}{slug}")
}

/// `post_format` 术语 slug → 格式 slug；前缀不匹配或未知返回 `None`。
pub fn slug_from_term(term: &str) -> Option<&'static str> {
    let rest = term.strip_prefix(TERM_PREFIX)?;
    SLUGS.iter().copied().find(|slug| *slug == rest)
}

/// 写库前把请求值收敛：`None` = 未提交（保留既有格式），串值走 [`normalize`]。
pub fn normalize_opt(value: &Option<String>) -> Option<String> {
    value.as_deref().map(normalize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_follows_wp_post_format_slugs() {
        assert_eq!(normalize("aside"), "aside");
        assert_eq!(normalize("  Gallery "), "gallery");
        assert_eq!(normalize("standard"), STANDARD);
        assert_eq!(normalize(""), STANDARD);
        assert_eq!(normalize("0"), STANDARD);
        assert_eq!(normalize("Aside"), "aside");
        // 未知 slug 与 `set_post_format()` 一致地落回标准格式，不报错。
        assert_eq!(normalize("podcast"), STANDARD);
        // `sanitize_key()` 式过滤后仍非法 → 标准格式。
        assert_eq!(normalize("po!st"), STANDARD);
    }

    #[test]
    fn term_slug_round_trips_with_prefix() {
        assert_eq!(term_slug("quote"), "post-format-quote");
        assert_eq!(term_slug("standard"), "");
        assert_eq!(term_slug(""), "");
        assert_eq!(slug_from_term("post-format-quote"), Some("quote"));
        assert_eq!(slug_from_term("post-format-post"), None);
        assert_eq!(slug_from_term("quote"), None);
    }

    #[test]
    fn strings_cover_standard_and_nine_formats() {
        assert_eq!(STRINGS.len(), SLUGS.len() + 1);
        assert_eq!(label("standard"), "标准");
        assert_eq!(label("aside"), "日志");
        assert_eq!(label("audio"), "音频");
        assert_eq!(label("podcast"), "");
        for slug in SLUGS {
            assert!(!label(slug).is_empty(), "{slug} 应有中文标签");
        }
    }
}
