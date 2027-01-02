//! 集成测试骨架。
//!
//! 这里从外部 crate 视角引用 `wordpress_rust` 库的公开 API，验证跨模块链接与纯函数行为。
//! 仓库内 `src/**#[cfg(test)]` 仍是单元测试层；需要数据库、文件系统或真实 HTTP 服务的
//! 用例（仓库层读写、处理器路由、媒体上传）在对应切片阶段补到本目录，不走单元测试。

use axum::http::StatusCode;
use wordpress_rust::auth::LoginError;
use wordpress_rust::error::RepoError;
use wordpress_rust::models::{AdminCredential, AdminUser, Capabilities, Capability};
use wordpress_rust::util::{
    EXCERPT_MAX_CHARS, excerpt_text, html_escape, is_published_page, page_path,
    render_archive_pagination, render_pagination, url_encode,
};

#[test]
fn html_escape_escapes_special_characters() {
    let escaped = html_escape(r#"<a href="x">&'"#);
    assert_eq!(escaped, "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
}

#[test]
fn credential_into_user_drops_password_field() {
    let credential = AdminCredential {
        id: 7,
        user_login: "admin".to_string(),
        display_name: "站点管理员".to_string(),
        user_pass: "secret-hash".to_string(),
    };
    let user: AdminUser = credential.into_user();
    assert_eq!(user.id, 7);
    assert_eq!(user.user_login, "admin");
    assert_eq!(user.display_name, "站点管理员");
}

#[test]
fn admin_user_serialization_exposes_no_secret_fields() {
    let credential = AdminCredential {
        id: 7,
        user_login: "admin".to_string(),
        display_name: "站点管理员".to_string(),
        user_pass: "$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx".to_string(),
    };
    let user: AdminUser = credential.into_user();
    let json = serde_json::to_string(&user).expect("AdminUser 应可序列化");

    for forbidden in [
        "user_pass",
        "password",
        "user_email",
        "email",
        "$2y$",
        "$P$",
        "$wp$",
    ] {
        assert!(
            !json.contains(forbidden),
            "对外序列化不应包含敏感字段或哈希形态：{forbidden}"
        );
    }
}

#[test]
fn login_error_carries_no_password_material() {
    for err in [LoginError::Locked, LoginError::Invalid] {
        let debug = format!("{err:?}");
        assert!(!debug.contains("$2y$"));
        assert!(!debug.contains("$P$"));
        assert!(!debug.contains("$wp$"));
    }
}

#[test]
fn administrator_capabilities_hold_admin_access_and_empty_does_not() {
    let admin = Capabilities::administrator();
    assert!(admin.has(Capability::AccessAdmin));

    let empty = Capabilities::empty();
    assert!(!empty.has(Capability::AccessAdmin));
}

#[test]
fn admin_user_from_credential_carries_administrator_capability() {
    let credential = AdminCredential {
        id: 3,
        user_login: "editor".to_string(),
        display_name: "编辑".to_string(),
        user_pass: "irrelevant-hash".to_string(),
    };
    let user: AdminUser = credential.into_user();
    assert!(user.capabilities.has(Capability::AccessAdmin));
}

#[test]
fn html_escape_neutralizes_script_injection() {
    let escaped = html_escape(r#"<script>alert("x")</script>"#);
    assert!(!escaped.contains("<script>"));
    assert!(!escaped.contains("</script>"));
    assert!(escaped.contains("&lt;script&gt;"));
}

#[test]
fn repo_error_maps_to_expected_status() {
    assert_eq!(
        RepoError::NotFound("未找到分类或标签".to_string()).status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        RepoError::InvalidInput("参数不合法".to_string()).status_code(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        RepoError::Internal(anyhow::anyhow!("存储失败")).status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[test]
fn pagination_renders_nothing_for_single_page() {
    assert_eq!(render_pagination(1, 1, "", "/", "s"), "");
    assert_eq!(render_pagination(1, 0, "", "/", "s"), "");
}

#[test]
fn pagination_renders_prev_and_next_at_middle_page() {
    let html = render_pagination(2, 3, "", "/", "s");
    assert!(html.contains("?paged=1\">上一页"));
    assert!(html.contains("?paged=3\">下一页"));
    assert!(!html.contains("&s="));
}

#[test]
fn pagination_hides_prev_on_first_page_and_next_on_last_page() {
    let first = render_pagination(1, 3, "", "/", "s");
    assert!(!first.contains("上一页"));
    assert!(first.contains("?paged=2\">下一页"));

    let last = render_pagination(3, 3, "", "/", "s");
    assert!(last.contains("?paged=2\">上一页"));
    assert!(!last.contains("下一页"));
}

#[test]
fn pagination_preserves_and_encodes_search_term() {
    let html = render_pagination(1, 2, "前端 博客", "/", "s");
    assert!(html.contains("&s="));
    assert!(html.contains(&format!("&s={}", url_encode("前端 博客"))));
}

#[test]
fn page_path_appends_wp_paged_segment() {
    assert_eq!(page_path("/", 1), "/");
    assert_eq!(page_path("/", 2), "/page/2/");
    assert_eq!(page_path("/category/tech", 3), "/category/tech/page/3/");
    assert_eq!(page_path("/category/tech/", 1), "/category/tech/");
    assert_eq!(page_path("", 2), "/page/2/");
}

#[test]
fn archive_pagination_uses_path_form_with_rel_attributes() {
    let html = render_archive_pagination(2, 3, "", "/category/tech", "s");
    assert!(
        html.contains(r#"rel="prev" href="/category/tech/""#),
        "{html}"
    );
    assert!(
        html.contains(r#"rel="next" href="/category/tech/page/3/""#),
        "{html}"
    );
    assert!(
        !html.contains("?page="),
        "前台分页不应再生成查询串形态：{html}"
    );
    let home = render_archive_pagination(1, 2, "", "/", "s");
    assert!(home.contains(r#"rel="next" href="/page/2/""#), "{home}");
}

#[test]
fn archive_pagination_keeps_search_term_in_query_string() {
    let html = render_archive_pagination(1, 2, "前端 博客", "/", "s");
    let want = format!("/page/2/?s={}", url_encode("前端 博客"));
    assert!(html.contains(&want), "{html}");
    assert_eq!(render_archive_pagination(1, 1, "x", "/", "s"), "");
}

#[test]
fn published_page_gate_only_accepts_published_page_type() {
    assert!(is_published_page("page", "publish"));
    assert!(!is_published_page("post", "publish"));
    assert!(!is_published_page("page", "draft"));
    assert!(!is_published_page("attachment", "publish"));
}

#[test]
fn excerpt_keeps_handwritten_summary() {
    let out = excerpt_text("  手写摘要  ", "<p>正文内容</p>", 20);
    assert_eq!(out, "手写摘要");
}

#[test]
fn excerpt_falls_back_to_stripped_content_when_empty() {
    let out = excerpt_text("", "<p>你好 <code>世界</code> 正文</p>", 20);
    assert_eq!(out, "你好 世界 正文");
}

#[test]
fn excerpt_truncates_long_content_with_ellipsis() {
    let content = "一".repeat(EXCERPT_MAX_CHARS + 30);
    let out = excerpt_text("", &content, EXCERPT_MAX_CHARS);
    assert!(out.ends_with('…'));
    assert_eq!(out.chars().count(), EXCERPT_MAX_CHARS + 1);
}
