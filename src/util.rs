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

/// 列表分页导航；仅一页时返回空串。`base_path` 为分页链接前缀（不含查询串）。
pub fn render_pagination(page: i64, total_pages: i64, search: &str, base_path: &str) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let search_part = if search.trim().is_empty() {
        String::new()
    } else {
        format!("&s={}", url_encode(search))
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
