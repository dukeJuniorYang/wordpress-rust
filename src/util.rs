//! 跨模块通用小工具。

/// 转义 HTML 文本，防止在模板插值处注入标签。
pub fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// 百分号编码查询参数值（保留未保留字符之外的安全字符）。
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 列表分页导航；仅一页时返回空串。`base_path` 为分页链接前缀（不含查询串），`query_key` 为筛选关键词参数名。
pub fn render_pagination(
    page: i64,
    total_pages: i64,
    search: &str,
    base_path: &str,
    query_key: &str,
) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let search_part = if search.trim().is_empty() {
        String::new()
    } else {
        format!("&{query_key}={}", url_encode(search))
    };
    let mut links: Vec<String> = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?page={prev}{search}">上一页</a>"#,
            base = html_escape(base_path),
            prev = page - 1,
            search = search_part
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?page={next}{search}">下一页</a>"#,
            base = html_escape(base_path),
            next = page + 1,
            search = search_part
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

/// 静态首页候选：必须是已发布的页面（`post_type=page` 且 `status=publish`）。
pub fn is_published_page(post_type: &str, status: &str) -> bool {
    post_type == "page" && status == "publish"
}

/// 列表摘要默认最大字符数（手写摘要不截断；仅正文回退时使用）。
pub const EXCERPT_MAX_CHARS: usize = 120;

/// 剥除 HTML 标签并折叠连续空白。
fn strip_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 取列表摘要：手写摘要非空时原样返回；为空则从正文剥标签后按字符截断，超长补省略号。
pub fn excerpt_text(excerpt: &str, content: &str, max_chars: usize) -> String {
    let trimmed = excerpt.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    let plain = strip_html(content);
    let plain = plain.trim();
    if plain.chars().count() <= max_chars {
        return plain.to_string();
    }
    let mut out: String = plain.chars().take(max_chars).collect();
    out.push('…');
    out
}
