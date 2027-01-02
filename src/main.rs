use wordpress_rust::{
    auth, config, date_fmt,
    error::{RepoError, RepoResult},
    logging, mail, media, models, post_format, publish_tick, ratelimit, repo, request_trace,
    site_time, state, trash_sweep, util,
};

use auth::AdminAuth;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Form, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{Html, IntoResponse, Json, Redirect, Response},
    routing::{get, post},
};
use config::{AppConfig, DatabaseBackend};
use mail::{
    MailConfig, NotificationKind, NullMailer, SmtpMailer, build_comment_approved_notify,
    build_comment_author_notify, build_comment_moderation_notify, build_new_user_notify,
    build_reset_password_notify, comment_author_recipients, comment_notification_kind,
};
use models::{
    AdminUserUpdate, AdminUserView, AttachmentRecord, AttachmentSummary, Author, Capability,
    CommentSummary, CommentVerdict, CommentWriteRequest, NewAdminUser, PostDetail, PostListItem,
    PostRow, PostWriteRequest, SettingsWriteRequest, SiteOptions, TermSummary, TermWriteRequest,
    count_comment_links, decide_comment_verdict, disallowed_key_hit, moderation_key_hit,
};
use repo::{AdminPostFilter, MysqlRepo, Repo, SqliteRepo};
use std::collections::HashMap;
use std::sync::Arc;

use state::AppState;
use tracing::{error, info};
use util::html_escape;
use util::{RESET_TOKEN_TTL_SECS, new_reset_token};
use wordpress_rust::password_hash::{
    POSTPASS_COOKIE, POSTPASS_MAX_AGE_SECS, hash_wp_password, postpass_cookie_matches,
    postpass_token, verify_wp_password,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = AppConfig::load()?;
    logging::init(&config);

    let repo: Arc<dyn Repo> = match config.backend {
        DatabaseBackend::Sqlite => Arc::new(SqliteRepo::new(&config).await?),
        DatabaseBackend::MySql | DatabaseBackend::MariaDb => {
            Arc::new(MysqlRepo::new(&config).await?)
        }
    };
    let auth = Arc::new(AdminAuth::new());
    // 按 SMTP 配置选择发送器：配置了主机则用真实 SMTP，构造失败回退空发送器；未配置用 NullMailer。
    let mail_config = MailConfig::from_env();
    let mailer: Arc<dyn mail::Mailer> = if mail_config.enabled() {
        match SmtpMailer::new(&mail_config) {
            Ok(smtp) => Arc::new(smtp),
            Err(err) => {
                tracing::warn!("SMTP 配置无效，回退空邮件发送器：{err}");
                Arc::new(NullMailer)
            }
        }
    } else {
        Arc::new(NullMailer)
    };
    // 前台表单限流（Q20 方案①）：评论按 WP comment_flood_interval，注册与找回按 IP 配额。
    let limiter = Arc::new(ratelimit::RateLimiter::new(
        ratelimit::Quota::new(config.comment_flood_interval_secs, 1),
        config.register_rate_limit,
        config.forgot_rate_limit,
    ));
    let state = AppState {
        repo,
        auth: auth.clone(),
        upload_dir: config.upload_dir.clone(),
        trusted_proxies: config.trusted_proxies.clone(),
        mailer,
        limiter,
        empty_trash_days: config.empty_trash_days,
    };

    // 前台与登录/退出无需鉴权；后台按路由组能力分组放行（见 T-08-3 / Q8）。
    let admin_home = Router::new()
        .route("/admin", get(admin_home))
        .route(
            "/admin/profile",
            get(admin_profile_page).post(admin_profile_submit),
        )
        .layer(from_fn_with_state(state.clone(), auth::require_admin));

    let admin_posts = gated(
        Router::new()
            .route("/admin/posts", get(admin_post_list_page))
            .route("/admin/posts/new", get(admin_post_new_page))
            .route("/admin/posts/{id}/edit", get(admin_post_edit_page))
            .route(
                "/admin/posts/{id}/revisions/{rev_id}",
                get(admin_post_revision_page),
            )
            .route(
                "/admin/api/posts/{id}/revisions/{rev_id}/restore",
                post(api_admin_post_revision_restore),
            )
            .route("/admin/api/posts", get(api_admin_post_list))
            .route("/admin/api/posts/bulk", post(api_admin_posts_bulk))
            .route("/admin/api/posts/new", post(api_admin_post_create))
            .route("/admin/api/posts/{id}/edit", post(api_admin_post_update))
            .route("/admin/api/posts/{id}/meta", post(api_admin_post_meta))
            .route("/admin/api/posts/{id}/trash", post(api_admin_post_trash))
            .route(
                "/admin/api/posts/{id}/restore",
                post(api_admin_post_restore),
            )
            .route("/admin/api/posts/{id}/sticky", post(api_admin_post_sticky))
            .route(
                "/admin/api/posts/{id}/unsticky",
                post(api_admin_post_unsticky),
            )
            .route("/admin/api/posts/{id}/delete", post(api_admin_post_delete))
            .route(
                "/admin/posts/{id}/quick-edit",
                get(admin_post_quick_edit_page),
            )
            .route(
                "/admin/api/posts/{id}/quick-edit",
                post(api_admin_post_quick_edit),
            ),
        &state,
        Capability::ManagePosts,
    );

    let admin_terms = gated(
        Router::new()
            .route("/admin/terms", get(admin_term_list_page))
            .route("/admin/terms/new", get(admin_term_new_page))
            .route("/admin/terms/{id}/edit", get(admin_term_edit_page))
            .route("/admin/api/terms", get(api_admin_term_list))
            .route("/admin/api/terms/new", post(api_admin_term_create))
            .route("/admin/api/terms/{id}/edit", post(api_admin_term_update))
            .route("/admin/api/terms/{id}/delete", post(api_admin_term_delete)),
        &state,
        Capability::ManageTerms,
    );

    let admin_settings = gated(
        Router::new()
            .route("/admin/settings", get(admin_settings_page))
            .route("/admin/api/settings", get(api_admin_settings_get))
            .route("/admin/api/settings", post(api_admin_settings_save))
            // 手动清理回收站与垃圾评论（G-17）：自动清理节流一小时，这里给可控触发入口。
            .route("/admin/api/maintenance/sweep", post(api_admin_sweep)),
        &state,
        Capability::ManageSettings,
    );

    let admin_comments = gated(
        Router::new()
            .route("/admin/comments", get(admin_comment_list_page))
            .route("/admin/api/comments", get(api_admin_comment_list))
            .route("/admin/comments/{id}/edit", get(admin_comment_edit_page))
            .route(
                "/admin/api/comments/{id}/edit",
                post(api_admin_comment_update),
            )
            .route(
                "/admin/api/comments/{id}/delete",
                post(api_admin_comment_delete),
            )
            .route(
                "/admin/api/comments/{id}/approve",
                post(api_admin_comment_approve),
            )
            .route(
                "/admin/api/comments/{id}/unapprove",
                post(api_admin_comment_unapprove),
            )
            .route(
                "/admin/api/comments/{id}/trash",
                post(api_admin_comment_trash),
            )
            .route(
                "/admin/api/comments/{id}/untrash",
                post(api_admin_comment_untrash),
            ),
        &state,
        Capability::ManageComments,
    );

    let admin_media = gated(
        Router::new()
            .route("/admin/media", get(media::admin_media_page))
            .route(
                "/admin/media/upload",
                post(media::admin_media_upload).layer(DefaultBodyLimit::max(
                    media::MAX_UPLOAD_BYTES + 2 * 1024 * 1024,
                )),
            )
            .route("/admin/media/{id}/edit", get(media::admin_media_edit_page))
            .route(
                "/admin/media/{id}/edit",
                post(media::admin_media_edit_submit),
            )
            .route("/admin/media/{id}/rotate", post(media::admin_media_rotate))
            .route("/admin/api/media", get(media::api_admin_media_list))
            .route(
                "/admin/api/media/{id}/delete",
                post(media::api_admin_media_delete),
            )
            .route(
                "/admin/api/media/{id}/edit",
                post(media::api_admin_media_update),
            )
            .route(
                "/admin/api/media/upload",
                post(media::api_admin_media_upload).layer(DefaultBodyLimit::max(
                    media::MAX_UPLOAD_BYTES + 2 * 1024 * 1024,
                )),
            ),
        &state,
        Capability::ManageMedia,
    );

    let admin_users = gated(
        Router::new()
            .route("/admin/users", get(admin_user_list_page))
            .route("/admin/users/new", get(admin_user_new_page))
            .route("/admin/users/{id}/edit", get(admin_user_edit_page))
            .route("/admin/api/users", get(api_admin_user_list))
            .route("/admin/api/users/new", post(api_admin_user_create))
            .route("/admin/api/users/{id}/edit", post(api_admin_user_update))
            .route("/admin/api/users/{id}/delete", post(api_admin_user_delete)),
        &state,
        Capability::ManageUsers,
    );

    let admin_protected = admin_home
        .merge(admin_posts)
        .merge(admin_terms)
        .merge(admin_settings)
        .merge(admin_comments)
        .merge(admin_media)
        .merge(admin_users)
        // 后台 CSRF 门禁（G-01）：带会话的写请求必须携带会话级 nonce。
        .layer(from_fn_with_state(state.clone(), csrf_guard));

    let app = Router::new()
        .route("/", get(front_page))
        .route("/health", get(health))
        .route("/api/posts", get(api_post_list))
        .route("/api/posts/{slug}", get(api_post_detail))
        .route("/posts/{slug}", get(article_detail_page))
        .route("/posts/{slug}/comments", post(comment_submit))
        .route("/category/{slug}", get(category_page))
        .route("/category/{slug}/", get(category_page))
        .route("/tag/{slug}", get(tag_page))
        .route("/tag/{slug}/", get(tag_page))
        .route("/{base}/{slug}", get(term_archive_by_base))
        .route("/{base}/{slug}/", get(term_archive_by_base))
        .route("/{a}/{b}/{c}", get(permalink_post_page_3))
        .route("/{a}/{b}/{c}/", get(permalink_post_page_3))
        .route("/{a}/{b}/{c}/{d}", get(permalink_post_page_4))
        .route("/{a}/{b}/{c}/{d}/", get(permalink_post_page_4))
        .route("/{a}/{b}/{c}/{d}/{e}", get(permalink_post_page_5))
        .route("/{a}/{b}/{c}/{d}/{e}/", get(permalink_post_page_5))
        // 前台归档分页（docs/17 G-24）：WP 形态 `/page/N/` 追加在归档路径之后。
        // 静态段 `page` 比同层的 `{c}` 参数段更具体，不会与固定链接兜底路由冲突。
        .route("/page/{n}", get(front_paged_page))
        .route("/page/{n}/", get(front_paged_page))
        .route("/{base}/{slug}/page/{n}", get(archive_paged_page))
        .route("/{base}/{slug}/page/{n}/", get(archive_paged_page))
        .route("/api/category/{slug}", get(api_category))
        .route("/api/tag/{slug}", get(api_tag))
        .route("/api/{base}/{slug}", get(api_term_by_base))
        .route("/author/{nicename}", get(author_page))
        .route("/author/{nicename}/", get(author_page))
        .route("/api/author/{nicename}", get(api_author))
        .route("/{slug}", get(page_page))
        // 归档与固定链接在 WP 里都以 `/` 结尾，这里给同一处理器补带尾斜杠的别名路由。
        .route("/{slug}/", get(page_page))
        .route("/api/page/{slug}", get(api_page))
        .route("/api/distribution", get(api_distribution))
        .route("/register", get(public_register_page))
        .route("/api/register", post(api_public_register))
        .route("/forgot-password", get(public_forgot_page))
        .route("/api/forgot-password", post(api_forgot_request))
        .route("/reset-password", get(public_reset_page))
        .route("/api/reset-password", post(api_reset_submit))
        .route("/wp-content/uploads/{*path}", get(media::serve_upload))
        .route("/attachment/{id}", get(attachment_page))
        .route("/robots.txt", get(robots_txt))
        .route("/sitemap.xml", get(sitemap_xml))
        .route("/feed", get(article_feed))
        .route("/feed/", get(article_feed))
        // 文章口令提交（G-20）：对齐 `wp-login.php?action=postpass` 的独立入口口径。
        .route("/postpass", post(postpass_submit))
        .merge(auth::admin_public_routes())
        .merge(admin_protected)
        // 显式 404 兜底：否则没匹配到任何路由的请求会落进后台路由组带出来的兜底，
        // 未登录时被重定向到登录页（历史缺陷，见 docs/17）。
        .fallback(fallback_not_found)
        // 到点发布 tick（WP 请求触发口径）：先于 trace 之外，节流通过时才查库转换。
        .layer(from_fn_with_state(
            state.clone(),
            publish_tick::publish_future_tick,
        ))
        // 回收站 / 垃圾评论自动清理（G-17，同样请求触发 + 节流）。
        .layer(from_fn_with_state(state.clone(), trash_sweep::sweep_tick))
        .with_state(state.clone())
        .layer(from_fn(request_trace::request_context))
        // 最外层：安全响应头 + `blog_public` 关闭时的 robots meta 注入。
        .layer(from_fn_with_state(state, seo_layer));

    let listener = tokio::net::TcpListener::bind(&config.bind_addr).await?;
    info!(
        "WordPress Rust demo listening on http://{}/ (backend: {}, table prefix: {})",
        config.bind_addr,
        config.backend.as_str(),
        config.table_prefix
    );
    info!("JSON article list: http://{}/api/posts", config.bind_addr);
    let make_svc = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, make_svc).await?;
    Ok(())
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

/// 全站 404 兜底：任何没匹配到路由的路径都返回前台 404 页，
/// 不再落进后台路由组带来的登录跳转。
async fn fallback_not_found() -> Response {
    not_found_html("未找到页面")
}

/// 解析客户端 IP：直连地址 +（可信代理清单命中时的）`X-Forwarded-For`。
fn client_ip_of(
    addr: &std::net::SocketAddr,
    headers: &HeaderMap,
    trusted_proxies: &[String],
) -> String {
    let xff = headers.get("X-Forwarded-For").and_then(|v| v.to_str().ok());
    util::resolve_client_ip(&addr.ip().to_string(), xff, trusted_proxies)
}

/// 429 JSON 响应（接口类），带 `Retry-After` 头。
fn too_many_requests_json(retry_after_secs: u64, message: &str) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after_secs.to_string())
                .unwrap_or(HeaderValue::from_static("60")),
        )],
        Json(serde_json::json!({
            "error": "rate_limited",
            "message": message,
            "retry_after": retry_after_secs,
        })),
    )
        .into_response()
}

/// 429 HTML 响应（表单页），带 `Retry-After` 头。
fn too_many_requests_html(retry_after_secs: u64, message: &str) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after_secs.to_string())
                .unwrap_or(HeaderValue::from_static("60")),
        )],
        Html(format!(
            "<p>{}</p><p><a href=\"/\">返回首页</a></p>",
            html_escape(message)
        )),
    )
        .into_response()
}

/// RSS 源最多输出的条目数，对齐 WP 缺省 `posts_per_rss`。
const FEED_MAX_ITEMS: usize = 10;

/// 文章 RSS 2.0 源（G-15 最小实现）：复用列表装配，保证条目链接与固定链接结构一致。
async fn article_feed(State(state): State<AppState>) -> Response {
    let query = ListQuery {
        page: Some(1),
        paged: None,
        search: None,
    };
    let payload = match build_list(&state, query).await {
        Ok(payload) => payload,
        Err(err) => return repo_error_response(err),
    };
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let body = render_article_feed(&options, &payload, FEED_MAX_ITEMS);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/rss+xml; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

/// 站点地图上限（只统计已发布内容；单文件 urlset，不分片）。
const SITEMAP_MAX_URLS: i64 = 2000;

/// 受保护文章在列表 / feed 里的摘要占位，对齐 WP `get_the_excerpt()` 的
/// 「There is no excerpt because this is a protected post.」中文口径（G-20）。
const PROTECTED_EXCERPT: &str = "没有摘要，因为这是一篇受保护的文章。";

/// 前台附件详情页（G-18）：`GET /attachment/{id}`，给附件一个独立可索引页面。
/// 记录不存在或不是附件都按 404 处理；非图片附件只给文件直链，不输出 `img`。
async fn attachment_page(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let record = match state.repo.attachment_record_by_id(id).await {
        Ok(Some(record)) => record,
        Ok(None) => return fallback_not_found().await,
        Err(err) => {
            tracing::error!(error = %err, "读取附件失败");
            return (StatusCode::INTERNAL_SERVER_ERROR, "服务器读取附件失败").into_response();
        }
    };
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let metadata = media::attachment_metadata_from_json(&record.metadata);
    // 归属文章链接只在父文章仍存在时展示，避免指向已删除内容。
    let parent = if record.parent_id > 0 {
        match state.repo.get_post_by_id(record.parent_id).await {
            Ok(Some(post)) => {
                let terms = state.repo.terms_for_post(post.id).await.unwrap_or_default();
                let author = state.repo.author(post.author_id).await.ok();
                let nicename = author
                    .as_ref()
                    .map(|item| item.nicename.as_str())
                    .unwrap_or_default();
                Some((
                    post.title.clone(),
                    post_url(&options, &post, &terms, nicename),
                ))
            }
            _ => None,
        }
    } else {
        None
    };
    let html = media::render_attachment_page(
        &record,
        metadata.as_ref(),
        &options,
        parent
            .as_ref()
            .map(|(title, url)| (title.as_str(), url.clone())),
    );
    Html(html).into_response()
}

/// 站点地图（G-16）：`GET /sitemap.xml`，输出 `urlset`，含首页、文章、页面、分类与标签归档。
async fn sitemap_xml(State(state): State<AppState>) -> Response {
    match build_sitemap(&state).await {
        Ok(body) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml; charset=utf-8"),
            )],
            body,
        )
            .into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn build_sitemap(state: &AppState) -> RepoResult<String> {
    let options = state.repo.site_options().await?;
    let posts = state.repo.list_posts(SITEMAP_MAX_URLS, 0).await?;
    let offset_minutes = site_offset_minutes(state).await;
    let pages = state.repo.list_pages().await?;
    let terms = state.repo.list_admin_terms(None).await?;

    let post_ids: Vec<i64> = posts.iter().map(|post| post.id).collect();
    let author_ids: Vec<i64> = posts.iter().map(|post| post.author_id).collect();
    let authors = state.repo.authors_by_ids(&author_ids).await?;
    let terms_map = state.repo.terms_for_posts(&post_ids).await?;

    let mut entries: Vec<(String, String)> = Vec::new();
    let home = options.home.trim_end_matches('/').to_string();
    entries.push((format!("{home}/"), String::new()));
    for post in &posts {
        let post_terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        let nicename = authors
            .get(&post.author_id)
            .map(|author| author.nicename.clone())
            .unwrap_or_default();
        entries.push((
            post_url(&options, post, &post_terms, &nicename),
            w3c_date(&post.modified, offset_minutes),
        ));
    }
    for page in &pages {
        entries.push((
            format!("{home}/{}", page.slug.trim_start_matches('/')),
            w3c_date(&page.modified, offset_minutes),
        ));
    }
    for term in &terms {
        entries.push((
            term_url(&options, &term.taxonomy, &term.slug),
            String::new(),
        ));
    }
    Ok(render_sitemap(&entries))
}

/// 组装 `urlset`。纯函数便于单测：`lastmod` 为空时不输出该标签。
fn render_sitemap(entries: &[(String, String)]) -> String {
    let mut body = String::new();
    for (loc, lastmod) in entries {
        body.push_str("<url><loc>");
        body.push_str(&html_escape(loc));
        body.push_str("</loc>");
        if !lastmod.is_empty() {
            body.push_str("<lastmod>");
            body.push_str(&html_escape(lastmod));
            body.push_str("</lastmod>");
        }
        body.push_str("</url>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{body}</urlset>"
    )
}

/// 站点本地时间戳转 W3C `lastmod` 形态（带站点时区偏移，绝对时刻与库内一致）；
/// 解析失败时返回空串，由调用方跳过该标签。
fn w3c_date(stamp: &str, offset_minutes: i32) -> String {
    let stamp = stamp.trim();
    let Some((date, time)) = stamp.split_once(' ') else {
        return String::new();
    };
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.abs();
    format!("{date}T{time}{sign}{:02}:{:02}", abs / 60, abs % 60)
}

/// 站点根地址：优先 `site_url`，回落 `home`，去掉尾部斜杠。
fn feed_home(options: &SiteOptions) -> &str {
    let site = options.site_url.trim().trim_end_matches('/');
    if site.is_empty() {
        options.home.trim().trim_end_matches('/')
    } else {
        site
    }
}

/// 组装 RSS 2.0 文档。纯函数便于单测：条目取列表 payload 的 `posts`，标题与链接原样透传。
fn render_article_feed(
    options: &SiteOptions,
    payload: &serde_json::Value,
    max_items: usize,
) -> String {
    let home = feed_home(options);
    let mut items = String::new();
    let mut last_build = String::new();
    if let Some(posts) = payload.get("posts").and_then(|value| value.as_array()) {
        for post in posts.iter().take(max_items) {
            let title = post
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let link = post.get("url").and_then(|v| v.as_str()).unwrap_or(home);
            let date_gmt = post
                .get("date_gmt")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let excerpt = post
                .get("excerpt")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if last_build.is_empty() {
                last_build = rfc822_date(date_gmt);
            }
            items.push_str(&format!(
                "<item><title>{}</title><link>{link}</link><guid isPermaLink=\"true\">{link}</guid><pubDate>{}</pubDate><description>{}</description></item>",
                html_escape(title),
                html_escape(&rfc822_date(date_gmt)),
                html_escape(excerpt),
                link = html_escape(link),
            ));
        }
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>{}</title><link>{}</link><description>{}</description><language>zh-CN</language><lastBuildDate>{last_build}</lastBuildDate>{items}</channel></rss>",
        html_escape(&options.title),
        html_escape(home),
        html_escape(&options.tagline),
    )
}

/// 把库内 UTC 时间戳（`YYYY-MM-DD HH:MM:SS`）转 RSS 要求的 RFC 822 形态。
/// 解析失败时原样返回，避免单条脏数据让整份 feed 失效。
fn rfc822_date(stamp: &str) -> String {
    let stamp = stamp.trim();
    let Some((date, time)) = stamp.split_once(' ') else {
        return stamp.to_string();
    };
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day)) = (parts.next(), parts.next(), parts.next()) else {
        return stamp.to_string();
    };
    let (Ok(year), Ok(month), Ok(day)) = (
        year.parse::<i32>(),
        month.parse::<u32>(),
        day.parse::<u32>(),
    ) else {
        return stamp.to_string();
    };
    let Some(weekday) = weekday_name(year, month, day) else {
        return stamp.to_string();
    };
    let Some(month_name) = MONTH_NAMES.get(month as usize - 1) else {
        return stamp.to_string();
    };
    format!("{weekday}, {day:02} {month_name} {year} {time} +0000")
}

const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// 公历星期（Sakamoto 算法，0 = 周日），越界月份返回 `None`。
fn weekday_name(year: i32, month: u32, day: u32) -> Option<&'static str> {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const OFFSETS: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let adjusted = if month < 3 { year - 1 } else { year };
    let index = (adjusted + adjusted / 4 - adjusted / 100
        + adjusted / 400
        + OFFSETS[month as usize - 1]
        + day as i32)
        % 7;
    NAMES.get((index + 7) as usize % 7).copied()
}

/// `/robots.txt`：对齐 WP `do_robots()` 与 `WP_Sitemaps::add_robots()` 的两种形态——
/// 站点允许收录时只挡后台并追加 `Sitemap:` 指针，关闭收录（`blog_public=0`）时整站
/// `Disallow: /` 且不给 sitemap 指针。
async fn robots_txt(State(state): State<AppState>) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let body = if options.blog_public {
        format!(
            "User-agent: *\nDisallow: /admin\nSitemap: {}/sitemap.xml\n",
            options.home.trim_end_matches('/')
        )
    } else {
        "User-agent: *\nDisallow: /\n".to_string()
    };
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

/// 站点层响应头：基础安全头 + `blog_public` 关闭时给 HTML 页面注入 `noindex`。
///
/// 对齐 WP 的两条行为：① `blog_public=0` 时 `wp_robots()` 输出
/// `<meta name="robots" content="noindex, nofollow">`；② 现代站点常规的防嗅探 / 防嵌入头。
/// 注入点是 `<head>` 里紧跟字符集声明之后，语义上等价于 WP 在 `wp_head` 输出的位置。
async fn seo_layer(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // 记录请求路径：canonical 需要原始 URI，`next.run(req)` 之后就拿不到了。
    let path = req.uri().path().to_string();
    let options = state.repo.site_options().await.ok();
    let public = options
        .as_ref()
        .map(|item| item.blog_public)
        .unwrap_or(true);
    let home = options
        .as_ref()
        .map(|item| item.home.clone())
        .unwrap_or_default();
    let title = options
        .as_ref()
        .map(|item| item.title.clone())
        .unwrap_or_default();
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("text/html"))
        .unwrap_or(false);
    if !is_html {
        return response;
    }
    let mut injection = String::new();
    if !public {
        injection.push_str(r#"<meta name="robots" content="noindex, nofollow">"#);
    }
    // canonical（G-16）：只给前台 200 的 HTML 自指；后台与接口不做，避免把管理页
    // 或 JSON 端点当成可索引内容。
    if response.status() == StatusCode::OK
        && !path.starts_with("/admin")
        && !path.starts_with("/api")
        && !path.starts_with("/wp-content")
    {
        let href = canonical_href(&home, &path);
        injection.push_str(&format!(
            r#"<link rel="canonical" href="{}">"#,
            html_escape(&href)
        ));
        // feed 自动发现（对齐 WP `feed_links()`）：每张前台 HTML 页在 head 里声明站点 feed，
        // 阅读器与浏览器扩展据此发现订阅地址，不需要用户手抄 `/feed`。
        injection.push_str(&feed_alternate_link(&home, &title));
    }
    if injection.is_empty() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // 4 MiB 足以覆盖任何页面；超限时放弃注入而不是截断响应。
    let Ok(bytes) = axum::body::to_bytes(body, 4 * 1024 * 1024).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let html = String::from_utf8_lossy(&bytes);
    let patched = html.replacen(
        r#"<meta charset="utf-8">"#,
        &format!(r#"<meta charset="utf-8">{injection}"#),
        1,
    );
    // 长度变了，交给下游按实际字节重算，避免沿用旧的 Content-Length。
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(patched))
}

/// 站点 feed 的自动发现声明，对齐 WP `feed_links()` 输出的
/// `<link rel="alternate" type="application/rss+xml" title="{blogname} &raquo; Feed" href="...">`。
///
/// 地址用不带尾斜杠的 `/feed`（路由对 `/feed` 与 `/feed/` 都响应），与 `sitemap.xml`
/// 里的无尾斜杠形态保持一致。
fn feed_alternate_link(home: &str, site_title: &str) -> String {
    let home = home.trim().trim_end_matches('/');
    let site_title = site_title.trim();
    // 标题先转义再拼实体，否则 `&raquo;` 会被二次转义成 `&amp;raquo;`。
    let label = if site_title.is_empty() {
        "Feed".to_string()
    } else {
        format!("{} &raquo; Feed", html_escape(site_title))
    };
    format!(
        r#"<link rel="alternate" type="application/rss+xml" title="{}" href="{}/feed">"#,
        label, home
    )
}

/// 自指 canonical 地址：`home` + 请求路径，折叠重复斜杠、去掉尾部斜杠（根路径保留 `/`）。
/// 查询串不进入 canonical——同一内容的分页 / 搜索参数不应各自成为一个规范地址。
fn canonical_href(home: &str, path: &str) -> String {
    let home = home.trim().trim_end_matches('/');
    let mut normalized = String::new();
    let mut last_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if last_slash {
                continue;
            }
            last_slash = true;
        } else {
            last_slash = false;
        }
        normalized.push(ch);
    }
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return format!("{home}/");
    }
    // 目录型路径统一补尾斜杠（对齐 WP pretty permalink 的 `/%postname%/`），文件型与
    // 无带斜杠路由的端点保持原形，否则 canonical 会指向 404。
    if directory_style_url(trimmed) {
        return format!("{home}{trimmed}/");
    }
    format!("{home}{trimmed}")
}

/// 规范化后的路径是否按目录型 URL 处理（需要尾斜杠）。
///
/// 排除三类：
/// - 文件型：末段含 `.`（`/sitemap.xml`、`/robots.txt`、`/wp-content/uploads/a.jpg`）；
/// - 日期归档：各段均为纯数字（`/2027`、`/2027/01/02`）——本项目的日期 301 与
///   `sitemap.xml` 都用无尾斜杠形态，保持一致；
/// - 无带斜杠路由的端点：`/attachment/{id}`、`/posts/{slug}`、`/register`、
///   `/forgot-password`、`/reset-password`、`/feed`。
fn directory_style_url(path: &str) -> bool {
    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let Some(last) = segments.last() else {
        return false;
    };
    if last.contains('.') {
        return false;
    }
    if segments
        .iter()
        .all(|segment| segment.chars().all(|ch| ch.is_ascii_digit()))
    {
        return false;
    }
    const FILE_LIKE_ENDPOINTS: [&str; 6] = [
        "attachment",
        "posts",
        "register",
        "forgot-password",
        "reset-password",
        "feed",
    ];
    !FILE_LIKE_ENDPOINTS.contains(&segments[0])
}

/// 后台写请求携带 CSRF 令牌的请求头（与 WP 的 `X-WP-Nonce` 同口径）。
const CSRF_NONCE_HEADER: &str = "x-wp-nonce";
/// 传统表单提交时 CSRF 令牌的字段名（与 WP 的 `_wpnonce` 同口径）。
const CSRF_FORM_FIELD: &str = "_wpnonce";
const CSRF_FAILED_MESSAGE: &str = "请求校验失败，请刷新后台页面后重试";
/// 读取响应体做注入时的上限；超限放弃注入而不是截断响应。
const CSRF_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// 后台 CSRF 门禁（`docs/17` G-01）。
///
/// 口径：
/// - 只有带有效会话的写请求（非 GET / HEAD / OPTIONS）才校验；匿名请求直接放行给
///   能力门禁，保持既有的 401 / 303 语义（「未登录」不应被报成「CSRF 失败」）。
/// - 令牌来源二选一：请求头 `X-WP-Nonce`（后台 JS fetch），或表单体里的 `_wpnonce`
///   （后台传统表单 post）。带 JSON 体的接口必须走请求头。
/// - 后台 HTML 页面统一注入一段脚本：把令牌写进 `var WP_NONCE`、给所有 POST 表单补
///   hidden 字段、并包装 `fetch` 自动加请求头，因此模板不用逐个手写令牌。
async fn csrf_guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let nonce = match state.auth.session_nonce(req.headers()) {
        Some(nonce) => nonce,
        None => return next.run(req).await,
    };
    let path = req.uri().path().to_string();
    let wants_json = path.starts_with("/admin/api");
    let mut req = req;
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let supplied = match req
            .headers()
            .get(CSRF_NONCE_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            Some(value) => Some(value.to_string()),
            None if is_form_body(req.headers()) => {
                let (parts, body) = req.into_parts();
                let bytes = match axum::body::to_bytes(body, CSRF_BODY_LIMIT).await {
                    Ok(bytes) => bytes,
                    Err(_) => return csrf_failed(wants_json),
                };
                let value = form_field_value(&bytes, CSRF_FORM_FIELD);
                req = Request::from_parts(parts, Body::from(bytes));
                value
            }
            None => None,
        };
        if !csrf_token_matches(&nonce, supplied.as_deref()) {
            return csrf_failed(wants_json);
        }
    }
    let response = next.run(req).await;
    if !path.starts_with("/admin") {
        return response;
    }
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("text/html"))
        .unwrap_or(false);
    if !is_html {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, CSRF_BODY_LIMIT).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let html = String::from_utf8_lossy(&bytes);
    let patched = inject_csrf_script(&html, &nonce);
    if patched == html {
        return Response::from_parts(parts, Body::from(bytes));
    }
    // 长度变了，交给下游重算 Content-Length。
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(patched))
}

fn is_form_body(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("application/x-www-form-urlencoded"))
        .unwrap_or(false)
}

/// 从 urlencoded 表单体里取指定字段的值（做 `+` 与百分号解码）。
fn form_field_value(body: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| form_url_decode(key).trim() == name)
        .map(|(_, value)| form_url_decode(value))
}

fn form_url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &input[index + 1..index + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 令牌比对：长度一致 + 常数时间比较，避免留下可测的时间差。
fn csrf_token_matches(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else {
        return false;
    };
    let supplied = supplied.trim();
    if supplied.is_empty() || supplied.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in supplied.as_bytes().iter().zip(expected.as_bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn csrf_failed(wants_json: bool) -> Response {
    if wants_json {
        let body = serde_json::json!({
            "error": "csrf_failed",
            "message": CSRF_FAILED_MESSAGE,
        });
        (StatusCode::FORBIDDEN, Json(body)).into_response()
    } else {
        let body = format!(
            r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>403</title><body><h1>403</h1><p>{}</p><p><a href="/admin/posts">返回后台</a></p></body></html>"#,
            html_escape(CSRF_FAILED_MESSAGE)
        );
        (StatusCode::FORBIDDEN, Html(body)).into_response()
    }
}

/// 后台页面注入的令牌脚本：暴露 `WP_NONCE`、给 POST 表单补 hidden 字段、包装 `fetch`。
fn csrf_script(nonce: &str) -> String {
    format!(
        r#"<script>var WP_NONCE="{nonce}";(function(){{function inject(){{var forms=document.querySelectorAll('form');for(var i=0;i<forms.length;i++){{var f=forms[i];var m=(f.getAttribute('method')||'').toLowerCase();if(m!=='post')continue;if(f.querySelector('input[name="_wpnonce"]'))continue;var h=document.createElement('input');h.type='hidden';h.name='_wpnonce';h.value=WP_NONCE;f.appendChild(h);}}}}if(document.readyState==='loading'){{document.addEventListener('DOMContentLoaded',inject);}}else{{inject();}}if(window.fetch){{var orig=window.fetch;window.fetch=function(input,init){{init=init||{{}};var h=new Headers(init.headers||{{}});if(!h.has('X-WP-Nonce'))h.set('X-WP-Nonce',WP_NONCE);init.headers=h;return orig.call(this,input,init);}};}}}})();</script>"#
    )
}

/// 在页面 `</body>` 之前插入令牌脚本；没有 `</body>` 时原样返回（不猜结构）。
fn inject_csrf_script(html: &str, nonce: &str) -> String {
    match html.rfind("</body>") {
        Some(index) => format!("{}{}{}", &html[..index], csrf_script(nonce), &html[index..]),
        None => html.to_string(),
    }
}

/// 把一组后台路由挂到指定细分能力的保护中间件下；状态随 `AppState` 克隆传递。
fn gated(routes: Router<AppState>, state: &AppState, required: Capability) -> Router<AppState> {
    let state = state.clone();
    routes.layer(from_fn(move |req: Request, next: Next| {
        let state = state.clone();
        async move { auth::gate(state, required, req, next).await }
    }))
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct AdminPostQuery {
    post_type: Option<String>,
    status: Option<String>,
    /// 页码，参数名对齐 WP 后台 `paged`（`WP_List_Table::get_pagenum()` 只读 `paged`）；
    /// `page` 保留为兼容别名，旧书签仍可用。
    #[serde(rename = "paged", alias = "page")]
    page: Option<i64>,
    /// 关键词（标题 / 正文 LIKE），对齐 WP `edit.php?s=`。
    q: Option<String>,
    /// 作者用户 ID，对齐 WP `edit.php?author=`。
    author: Option<i64>,
    /// 分类 term_id，对齐 WP `edit.php?cat=`。
    category: Option<i64>,
    /// `post_date` 下界 / 上界（含），日期输入框给 `YYYY-MM-DD`。
    after: Option<String>,
    before: Option<String>,
}

impl AdminPostQuery {
    /// 把查询参数归一成 repo 侧筛选条件：空值与 `all` 都按不过滤处理。
    fn to_filter(&self) -> repo::AdminPostFilter {
        repo::AdminPostFilter {
            post_type: self.post_type.clone().unwrap_or_else(|| "post".to_string()),
            status: self.status.clone(),
            keyword: self.q.clone(),
            author_id: self.author,
            term_id: self.category,
            after_date: self.after.clone(),
            before_date: self.before.clone(),
        }
        .normalized()
    }

    /// 分页链接要保留的查询串（不含 `page`），已 URL 编码并带前导 `&`；无附加条件时为空串。
    fn pagination_suffix(&self) -> String {
        let filter = self.to_filter();
        let mut parts = Vec::new();
        if filter.post_type != "post" {
            parts.push(format!("post_type={}", util::url_encode(&filter.post_type)));
        }
        if let Some(status) = filter.status.as_deref() {
            parts.push(format!("status={}", util::url_encode(status)));
        }
        if let Some(keyword) = filter.keyword.as_deref() {
            parts.push(format!("q={}", util::url_encode(keyword)));
        }
        if let Some(author) = filter.author_id {
            parts.push(format!("author={author}"));
        }
        if let Some(term) = filter.term_id {
            parts.push(format!("category={term}"));
        }
        if let Some(after) = filter.after_date.as_deref() {
            parts.push(format!("after={}", util::url_encode(after)));
        }
        if let Some(before) = filter.before_date.as_deref() {
            parts.push(format!("before={}", util::url_encode(before)));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("&{}", parts.join("&"))
        }
    }
}

/// 后台用户列表每页条数（G-11）。
const USER_PER_PAGE: i64 = 20;

/// 后台用户列表筛选与分页参数：`q` 关键词、`role` 角色名，口径对齐 WP `users.php`。
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct AdminUserQuery {
    q: Option<String>,
    role: Option<String>,
    /// 页码，参数名对齐 WP 后台 `paged`；`page` 为兼容别名。
    #[serde(rename = "paged", alias = "page")]
    page: Option<i64>,
}

impl AdminUserQuery {
    fn to_filter(&self) -> repo::AdminUserFilter {
        repo::AdminUserFilter {
            keyword: self.q.clone(),
            role: self.role.clone(),
        }
        .normalized()
    }

    /// 分页链接要保留的查询串（不含 `page`），已编码并带前导 `&`。
    fn pagination_suffix(&self) -> String {
        let filter = self.to_filter();
        let mut parts = Vec::new();
        if let Some(keyword) = filter.keyword.as_deref() {
            parts.push(format!("q={}", util::url_encode(keyword)));
        }
        if let Some(role) = filter.role.as_deref() {
            parts.push(format!("role={}", util::url_encode(role)));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("&{}", parts.join("&"))
        }
    }
}

/// 后台可选角色列表（显示文案, 角色名），与 `Capabilities::from_role_names` 支持的角色一致。
const ADMIN_ROLE_CHOICES: [(&str, &str); 5] = [
    ("administrator", "管理员"),
    ("editor", "编辑"),
    ("author", "作者"),
    ("contributor", "投稿者"),
    ("subscriber", "订阅者"),
];

/// 封面候选网格的内嵌搜索与分页参数（复用媒体列表的关键词过滤与计数通路）。
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct CoverQuery {
    q: Option<String>,
    /// 页码，参数名对齐 WP 后台 `paged`；`page` 为兼容别名。
    #[serde(rename = "paged", alias = "page")]
    page: Option<i64>,
}

/// 封面候选网格每页条数。
const COVER_PER_PAGE: i64 = 12;

/// 封面候选分页结果：当前页候选卡片与分页上下文。
struct CoverPickerState {
    candidates: Vec<CoverCandidate>,
    keyword: String,
    page: i64,
    total_pages: i64,
}

/// 后台评论列表筛选与分页参数：`status` 为 all/approved/pending。
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct CommentQuery {
    status: Option<String>,
    /// 页码，参数名对齐 WP 后台 `paged`；`page` 为兼容别名。
    #[serde(rename = "paged", alias = "page")]
    page: Option<i64>,
}

/// 后台评论列表每页条数。
const COMMENT_PER_PAGE: i64 = 10;

/// 后台文章列表每页条数。
const POST_PER_PAGE: i64 = 10;

/// 把前端状态参数归一为 repo 过滤口径：approved→已审、pending→待审、spam/trash→对应状态，其余→不过滤。
fn comment_approved_filter(status: Option<&str>) -> Option<&str> {
    match status.map(str::trim) {
        Some("approved") => Some("1"),
        Some("pending") => Some("0"),
        Some("spam") => Some("spam"),
        Some("trash") => Some("trash"),
        _ => None,
    }
}

/// 后台评论状态标签与徽标样式。
fn comment_status_badge(approved: &str) -> String {
    match approved {
        "1" => r#"<span class="badge badge-approved">已审</span>"#.to_string(),
        "spam" => r#"<span class="badge badge-pending">垃圾</span>"#.to_string(),
        "trash" => r#"<span class="badge badge-pending">回收站</span>"#.to_string(),
        _ => r#"<span class="badge badge-pending">待审</span>"#.to_string(),
    }
}

async fn api_admin_post_list(
    State(state): State<AppState>,
    Query(query): Query<AdminPostQuery>,
) -> Response {
    let filter = query.to_filter();
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * POST_PER_PAGE;
    let total = match state.repo.count_admin_posts_filtered(&filter).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    match state
        .repo
        .list_admin_posts_filtered(&filter, POST_PER_PAGE, offset)
        .await
    {
        Ok(posts) => {
            let total_pages = (total + POST_PER_PAGE - 1) / POST_PER_PAGE.max(1);
            Json(serde_json::json!({
                "count": posts.len(),
                "total": total,
                "page": page,
                "per_page": POST_PER_PAGE,
                "total_pages": total_pages,
                "posts": posts,
            }))
            .into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

/// 仪表盘聚合视图；只读，不承接 DB 行映射。
struct DashboardSummary {
    post_count: i64,
    page_count: i64,
    comment_count: i64,
    attachment_count: i64,
    recent_posts: Vec<PostRow>,
    recent_comments: Vec<CommentSummary>,
    recent_attachments: Vec<AttachmentRecord>,
}

/// 仪表盘「最近动态」每条目的展示上限。
const DASHBOARD_RECENT_LIMIT: usize = 5;

/// 由已取回的列表组装仪表盘聚合视图：计数取同源后台列表长度，最近动态按入参顺序截断。
/// 纯函数，不含 SQL / HTTP，便于单测。
#[allow(clippy::too_many_arguments)]
fn build_dashboard_summary(
    posts: &[PostRow],
    _pages: &[PostRow],
    comments: &[CommentSummary],
    attachments: &[AttachmentRecord],
    post_count: i64,
    page_count: i64,
    comment_count: i64,
    attachment_count: i64,
) -> DashboardSummary {
    DashboardSummary {
        post_count,
        page_count,
        comment_count,
        attachment_count,
        recent_posts: posts.iter().take(DASHBOARD_RECENT_LIMIT).cloned().collect(),
        recent_comments: comments
            .iter()
            .take(DASHBOARD_RECENT_LIMIT)
            .cloned()
            .collect(),
        recent_attachments: attachments
            .iter()
            .take(DASHBOARD_RECENT_LIMIT)
            .cloned()
            .collect(),
    }
}

async fn admin_home(State(state): State<AppState>) -> Response {
    let posts = match state
        .repo
        .list_admin_posts("post", None, DASHBOARD_RECENT_LIMIT as i64, 0)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return repo_error_response(err),
    };
    let pages = match state
        .repo
        .list_admin_posts("page", None, DASHBOARD_RECENT_LIMIT as i64, 0)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return repo_error_response(err),
    };
    let post_count = match state.repo.count_admin_posts("post", None).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    let page_count = match state.repo.count_admin_posts("page", None).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    let comment_count = match state.repo.count_admin_comments(None).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    let attachment_count = match state.repo.count_attachments(None).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    let recent_comments = match state
        .repo
        .list_admin_comments(None, DASHBOARD_RECENT_LIMIT as i64, 0)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return repo_error_response(err),
    };
    let recent_attachments = match state
        .repo
        .list_attachments(None, DASHBOARD_RECENT_LIMIT as i64, 0)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return repo_error_response(err),
    };
    let summary = build_dashboard_summary(
        &posts,
        &pages,
        &recent_comments,
        &recent_attachments,
        post_count,
        page_count,
        comment_count,
        attachment_count,
    );
    let offset_minutes = site_offset_minutes(&state).await;
    Html(render_admin_dashboard(&summary, offset_minutes)).into_response()
}

async fn admin_post_list_page(
    State(state): State<AppState>,
    Query(query): Query<AdminPostQuery>,
) -> Response {
    let filter = query.to_filter();
    let suffix = query.pagination_suffix();
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * POST_PER_PAGE;
    let sticky = match state.repo.sticky_post_ids().await {
        Ok(sticky) => sticky,
        Err(err) => return repo_error_response(err),
    };
    let total = match state.repo.count_admin_posts_filtered(&filter).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    match state
        .repo
        .list_admin_posts_filtered(&filter, POST_PER_PAGE, offset)
        .await
    {
        Ok(posts) => {
            let total_pages = (total + POST_PER_PAGE - 1) / POST_PER_PAGE.max(1);
            if let Some(response) =
                admin_page_overflow_redirect("/admin/posts", page, total_pages, &suffix)
            {
                return response;
            }
            let offset_minutes = site_offset_minutes(&state).await;
            // 筛选下拉数据取不到时降级为空表，不让筛选面板坏掉整个列表。
            let authors = state.repo.list_admin_users().await.unwrap_or_default();
            let terms = state
                .repo
                .list_admin_terms(Some("category"))
                .await
                .unwrap_or_default();
            Html(render_admin_post_list(
                &filter,
                &posts,
                &sticky,
                &authors,
                &terms,
                page,
                total,
                total_pages,
                &suffix,
                offset_minutes,
                recycle_bin_enabled(state.empty_trash_days),
            ))
            .into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

/// 手动触发一轮回收站 / 垃圾评论清理（G-17 的可控入口，也是自动化验收的触发点）。
///
/// 自动清理走请求触发的节流口径（`trash_sweep::sweep_tick`），一小时一轮，自动化里等不到；
/// 这里提供显式触发 `POST /admin/api/maintenance/sweep`。`EMPTY_TRASH_DAYS=0` 表示回收站被禁用
/// （移入即永久删除，不会产生 `trash` 状态），此时直接返回 `skipped`，与中间件口径一致。
async fn api_admin_sweep(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let days = state.empty_trash_days;
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("application/json"))
        .unwrap_or(false);
    if days <= 0 {
        return if wants_json {
            Json(serde_json::json!({ "days": days, "posts": 0, "comments": 0, "skipped": true }))
                .into_response()
        } else {
            Redirect::to("/admin/media?cleanup=skipped").into_response()
        };
    }
    match trash_sweep::sweep(&state, days).await {
        Ok((posts, comments)) => {
            if wants_json {
                Json(serde_json::json!({ "days": days, "posts": posts, "comments": comments }))
                    .into_response()
            } else {
                Redirect::to(&format!(
                    "/admin/media?cleanup=posts:{posts},comments:{comments}"
                ))
                .into_response()
            }
        }
        Err(message) => {
            tracing::error!(error = %message, "手动清理回收站失败");
            if wants_json {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": message })),
                )
                    .into_response()
            } else {
                Redirect::to("/admin/media?cleanup=failed").into_response()
            }
        }
    }
}

/// 后台文章批量操作（G-10）：表单提交 `action` + 逗号分隔的 `ids`，逐条调用单条写入通路。
///
/// 表单提交返回 303 回列表（带 `return_to`），请求头 `Accept: application/json` 时返回
/// `{ action, requested, processed, failed }`，便于验收脚本断言每条结果互不影响。
async fn api_admin_posts_bulk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let action = form
        .get("action")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let ids: Vec<i64> = form
        .get("ids")
        .map(|value| {
            value
                .split(',')
                .filter_map(|part| part.trim().parse::<i64>().ok())
                .collect()
        })
        .unwrap_or_default();
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("application/json"))
        .unwrap_or(false);
    // 只允许回到后台文章列表，避免 `return_to` 变成开放重定向。
    let return_to = form
        .get("return_to")
        .map(|value| value.trim().to_string())
        .filter(|value| value.starts_with("/admin/posts"))
        .unwrap_or_else(|| "/admin/posts".to_string());

    let mut processed = 0usize;
    let mut failed: Vec<i64> = Vec::new();
    for id in &ids {
        let outcome = match action.as_str() {
            "trash" => trash_or_delete_post(&state, *id).await.map(|_| ()),
            "restore" => state.repo.restore_post(*id).await,
            "delete" => state.repo.delete_post_permanently(*id).await,
            "sticky" => state.repo.set_sticky(*id, true).await,
            "unsticky" => state.repo.set_sticky(*id, false).await,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "未知的批量操作" })),
                )
                    .into_response();
            }
        };
        match outcome {
            Ok(()) => processed += 1,
            Err(err) => {
                // 单条失败不影响其余条目；逐条记录失败原因便于排查。
                error!(post_id = *id, action = %action, error = %err, "批量操作单条失败");
                failed.push(*id);
            }
        }
    }

    if wants_json {
        return Json(serde_json::json!({
            "action": action,
            "requested": ids.len(),
            "processed": processed,
            "failed": failed,
        }))
        .into_response();
    }
    Redirect::to(&return_to).into_response()
}

async fn admin_comment_list_page(
    State(state): State<AppState>,
    Query(query): Query<CommentQuery>,
) -> Response {
    let status = query.status.clone();
    let approved = comment_approved_filter(status.as_deref());
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * COMMENT_PER_PAGE;
    let offset_minutes = site_offset_minutes(&state).await;
    let total = match state.repo.count_admin_comments(approved).await {
        Ok(total) => total,
        Err(err) => {
            error!(error = %err, "读取评论总数失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_admin_comment_list(
                    &[],
                    None,
                    status.as_deref(),
                    page,
                    1,
                    offset_minutes,
                )),
            )
                .into_response();
        }
    };
    match state
        .repo
        .list_admin_comments(approved, COMMENT_PER_PAGE, offset)
        .await
    {
        Ok(records) => {
            let total_pages = (total + COMMENT_PER_PAGE - 1) / COMMENT_PER_PAGE.max(1);
            let suffix = match status.as_deref().map(str::trim) {
                Some(s) if !s.is_empty() => format!("&status={}", util::url_encode(s)),
                _ => String::new(),
            };
            if let Some(response) =
                admin_page_overflow_redirect("/admin/comments", page, total_pages, &suffix)
            {
                return response;
            }
            Html(render_admin_comment_list(
                &records,
                None,
                status.as_deref(),
                page,
                total_pages,
                offset_minutes,
            ))
            .into_response()
        }
        Err(err) => {
            error!(error = %err, "读取评论列表失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_admin_comment_list(
                    &[],
                    None,
                    status.as_deref(),
                    page,
                    1,
                    offset_minutes,
                )),
            )
                .into_response()
        }
    }
}

async fn api_admin_comment_list(
    State(state): State<AppState>,
    Query(query): Query<CommentQuery>,
) -> Response {
    let approved = comment_approved_filter(query.status.as_deref());
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * COMMENT_PER_PAGE;
    let total = match state.repo.count_admin_comments(approved).await {
        Ok(total) => total,
        Err(err) => {
            error!(error = %err, "读取评论列表总数失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器读取评论数据失败" })),
            )
                .into_response();
        }
    };
    match state
        .repo
        .list_admin_comments(approved, COMMENT_PER_PAGE, offset)
        .await
    {
        Ok(records) => {
            let total_pages = (total + COMMENT_PER_PAGE - 1) / COMMENT_PER_PAGE.max(1);
            Json(serde_json::json!({
                "count": records.len(),
                "total": total,
                "page": page,
                "per_page": COMMENT_PER_PAGE,
                "total_pages": total_pages,
                "items": records,
            }))
            .into_response()
        }
        Err(err) => {
            error!(error = %err, "读取评论列表失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器读取评论数据失败" })),
            )
                .into_response()
        }
    }
}

async fn api_admin_comment_approve(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state
        .repo
        .set_comment_status(id, CommentVerdict::Approved)
        .await
    {
        Ok(()) => {
            // 审核通过后通知文章作者与被回复者（G-14）；与管理员通知互不替代。
            notify_comment_authors(&state, id).await;
            Json(serde_json::json!({ "id": id, "status": "approved" })).into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_comment_unapprove(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state
        .repo
        .set_comment_status(id, CommentVerdict::Pending)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "unapproved" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 后台把评论移入垃圾箱（对齐 WP `wp_trash_comment()`：`comment_approved` 置 `trash`，
/// 同时把已批准评论从文章计数里扣掉；前台只取 `comment_approved='1'`，移入后即不可见）。
async fn api_admin_comment_trash(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state
        .repo
        .set_comment_status(id, CommentVerdict::Trash)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "trashed" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 从垃圾箱还原（对齐 WP `wp_untrash_comment()`：还原后回到待审 `comment_approved='0'`，
/// 与 WP 一致不做「还原为已批准」的自动恢复）。
async fn api_admin_comment_untrash(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state
        .repo
        .set_comment_status(id, CommentVerdict::Pending)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "pending" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_comment_edit_page(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.comment_admin_by_id(id).await {
        Ok(Some(comment)) => Html(render_admin_comment_edit_form(&comment)).into_response(),
        Ok(None) => not_found_html("未找到评论"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_comment_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let author = form
        .get("author")
        .map(|v| v.trim())
        .unwrap_or_default()
        .to_string();
    let content = form
        .get("content")
        .map(|v| v.trim())
        .unwrap_or_default()
        .to_string();
    if content.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "评论内容不能为空" })),
        )
            .into_response();
    }
    match state.repo.update_comment(id, &author, &content).await {
        Ok(()) => Redirect::to("/admin/comments").into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_comment_delete(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.delete_comment(id).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "deleted" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_post_new_page(
    State(state): State<AppState>,
    Query(query): Query<CoverQuery>,
) -> Response {
    let cover = list_cover_candidates(&state, &query).await;
    let offset_minutes = site_offset_minutes(&state).await;
    Html(render_admin_post_form(
        None,
        None,
        None,
        &cover,
        &[],
        &[],
        offset_minutes,
        &[],
        "",
        post_format::STANDARD,
    ))
    .into_response()
}

async fn admin_post_edit_page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<CoverQuery>,
) -> Response {
    match state.repo.get_post_by_id(id).await {
        Ok(Some(post)) => {
            let terms = state.repo.terms_for_post(post.id).await.unwrap_or_default();
            let thumbnail = state
                .repo
                .thumbnail_for_post(post.id)
                .await
                .unwrap_or_default();
            let revisions = state.repo.list_revisions(post.id).await.unwrap_or_default();
            let author_ids: Vec<i64> = revisions.iter().map(|r| r.author_id).collect();
            let authors = state
                .repo
                .authors_by_ids(&author_ids)
                .await
                .unwrap_or_default();
            let revision_authors: Vec<String> = revisions
                .iter()
                .map(|r| {
                    authors
                        .get(&r.author_id)
                        .map(|a| a.display_name.clone())
                        .unwrap_or_else(|| "未命名作者".to_string())
                })
                .collect();
            let cover = list_cover_candidates(&state, &query).await;
            let offset_minutes = site_offset_minutes(&state).await;
            // 只展示非 `_` 前缀键：内部键归代码维护（Q22 / `is_protected_meta()`）。
            let custom_fields =
                visible_custom_fields(state.repo.list_post_meta(post.id).await.unwrap_or_default());
            Html(render_admin_post_form(
                Some(&post),
                Some(terms),
                thumbnail.as_ref(),
                &cover,
                &revisions,
                &revision_authors,
                offset_minutes,
                &custom_fields,
                // 口令明文回显（Q23）：后台要能看见 / 改 / 清空当前口令。
                &state.repo.post_password(post.id).await.unwrap_or_default(),
                // 格式单选（G-21）：当前 `post_format` 术语对应的 slug，无格式回显标准。
                &state
                    .repo
                    .post_format(post.id)
                    .await
                    .unwrap_or_default()
                    .unwrap_or_else(|| post_format::STANDARD.to_string()),
            ))
            .into_response()
        }
        Ok(None) => not_found_html("未找到文章"),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_post_revision_page(
    State(state): State<AppState>,
    Path((id, rev_id)): Path<(i64, i64)>,
) -> Response {
    let main = match state.repo.get_post_by_id(id).await {
        Ok(Some(post)) => post,
        Ok(None) => return not_found_html("未找到文章"),
        Err(err) => return repo_error_response(err),
    };
    let revisions = match state.repo.list_revisions(id).await {
        Ok(rows) => rows,
        Err(err) => return repo_error_response(err),
    };
    let Some(rev_index) = revisions.iter().position(|r| r.id == rev_id) else {
        return not_found_html("未找到修订记录");
    };
    let Some(revision) = revisions.iter().find(|r| r.id == rev_id) else {
        return not_found_html("未找到修订记录");
    };
    let rev_seq = revision_sequence(rev_index, revisions.len());
    let main_author = state
        .repo
        .author(main.author_id)
        .await
        .map(|a| a.display_name)
        .unwrap_or_else(|_| "未命名作者".to_string());
    let rev_author = state
        .repo
        .author(revision.author_id)
        .await
        .map(|a| a.display_name)
        .unwrap_or_else(|_| "未命名作者".to_string());
    let offset_minutes = site_offset_minutes(&state).await;
    Html(render_admin_revision_compare(
        &main,
        revision,
        &main_author,
        &rev_author,
        rev_seq,
        offset_minutes,
    ))
    .into_response()
}

async fn api_admin_post_create(
    State(state): State<AppState>,
    Json(request): Json<PostWriteRequest>,
) -> Response {
    if let Some(message) = post_password_invalid(&request.password) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response();
    }
    // 新建即选定「定时」时必须给出时刻，否则会落成一条没有排期的 future 文章。
    if request.status.trim() == "future"
        && request
            .scheduled_at
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "定时发布需填写发布日期" })),
        )
            .into_response();
    }
    match state.repo.upsert_post(&request).await {
        Ok(id) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "status": "created" })),
        )
            .into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_post_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<PostWriteRequest>,
) -> Response {
    if let Some(message) = post_password_invalid(&request.password) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response();
    }
    match state.repo.get_post_by_id(id).await {
        Ok(Some(_)) => match state.repo.update_post(id, &request).await {
            Ok(()) => Json(serde_json::json!({ "id": id, "status": "updated" })).into_response(),
            Err(err) => repo_error_response(err),
        },
        Ok(None) => not_found_json("未找到文章"),
        Err(err) => repo_error_response(err),
    }
}

/// 文章查看口令的最大长度。WP 后台表单口径为 255 字符（`wp_posts.post_password` 列本身是 TEXT，
/// 由表单层挡超长），这里同样在写入口直接拒绝，避免超长口令把表单 / Cookie 撑爆（G-20）。
const POST_PASSWORD_MAX_CHARS: usize = 255;

/// 口令长度校验：`None`（未提交）与空串（清空）都合法，只有超长才报错。
fn post_password_invalid(password: &Option<String>) -> Option<String> {
    let value = password.as_deref()?;
    if value.chars().count() > POST_PASSWORD_MAX_CHARS {
        return Some(format!("口令不能超过 {POST_PASSWORD_MAX_CHARS} 个字符"));
    }
    None
}

/// 自定义字段提交入参（表单编码，来自文章编辑页的字段表单）。
#[derive(serde::Deserialize)]
struct PostMetaForm {
    /// `add`（键不存在则新建）/ `update`（覆盖值）/ `delete`。
    action: String,
    #[serde(default)]
    meta_key: String,
    #[serde(default)]
    meta_value: String,
}

/// 后台自定义字段编辑（G-19 / Q22）：`add` / `update` / `delete` 三种动作。
///
/// 口径对齐 WP 自定义字段框：只允许非 `_` 前缀键（`is_protected_meta()`），键名不能为空、
/// 不能带空白、上限 191 字符（见 [`util::validate_custom_meta_key`]）。成功后 303 回编辑页，
/// 与 WP 后台表单提交后的回跳一致。
async fn api_admin_post_meta(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<PostMetaForm>,
) -> Response {
    match state.repo.get_post_by_id(id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found_html("未找到文章"),
        Err(err) => return repo_error_response(err),
    }
    let key = match util::validate_custom_meta_key(&form.meta_key) {
        Ok(key) => key,
        Err(message) => return bad_request_html(message),
    };
    let result = match form.action.trim() {
        "add" | "update" => {
            state
                .repo
                .set_post_meta(id, &key, form.meta_value.as_str())
                .await
        }
        "delete" => state.repo.delete_post_meta(id, &key).await,
        _ => return bad_request_html("未知的自定义字段操作"),
    };
    match result {
        Ok(()) => Redirect::to(&format!("/admin/posts/{id}/edit")).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 快速编辑入参：回写标题 / slug / 状态 / 归属分类标签，可选定时时刻；其余字段沿用既有文章。
#[derive(serde::Deserialize)]
struct QuickEditRequest {
    title: String,
    slug: String,
    status: String,
    #[serde(default)]
    terms: Vec<i64>,
    /// 定时发布时刻（站点本地时间）；仅状态为 `future` 时生效。
    #[serde(default)]
    scheduled_at: Option<String>,
}

/// 由既有文章与快速编辑输入拼装更新请求；保留正文、摘要、作者、评论开关、父级 / 排序与封面。
/// 纯函数，不含 SQL / HTTP，便于单测。
fn build_post_write_from_quick(existing: &PostRow, input: &QuickEditRequest) -> PostWriteRequest {
    PostWriteRequest {
        title: input.title.trim().to_string(),
        content: existing.content.clone(),
        excerpt: existing.excerpt.clone(),
        slug: input.slug.trim().to_string(),
        status: input.status.clone(),
        post_type: existing.post_type.clone(),
        author_id: Some(existing.author_id),
        comment_status: existing.comment_status.clone(),
        terms: input.terms.clone(),
        parent_id: Some(existing.parent_id),
        menu_order: Some(existing.menu_order),
        thumbnail_id: None,
        scheduled_at: input.scheduled_at.clone(),
        // 快速编辑不碰口令：`None` 让 UPDATE 走 `COALESCE(?, post_password)` 保留既有值（G-20）。
        password: None,
        // 快速编辑也不碰格式：`None` 让 `update_post` 保住既有 `post_format` 关系（G-21）。
        format: None,
    }
}

async fn admin_post_quick_edit_page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.repo.get_post_by_id(id).await {
        Ok(Some(post)) => {
            let terms = state.repo.terms_for_post(post.id).await.unwrap_or_default();
            let all_terms = state.repo.list_admin_terms(None).await.unwrap_or_default();
            let offset_minutes = site_offset_minutes(&state).await;
            Html(render_admin_post_quick_edit_form(
                &post,
                &terms,
                &all_terms,
                offset_minutes,
            ))
            .into_response()
        }
        Ok(None) => not_found_html("未找到文章"),
        Err(err) => repo_error_response(err),
    }
}

/// 读取站点时区偏移（分钟）：取自站点设置 `gmt_offset`，读失败按 0 处理（不阻断页面渲染）。
async fn site_offset_minutes(state: &AppState) -> i32 {
    state
        .repo
        .site_options()
        .await
        .map(|options| site_time::offset_minutes(options.gmt_offset))
        .unwrap_or(0)
}

async fn api_admin_post_quick_edit(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<QuickEditRequest>,
) -> Response {
    let existing = match state.repo.get_post_by_id(id).await {
        Ok(Some(post)) => post,
        Ok(None) => return not_found_json("未找到文章"),
        Err(err) => return repo_error_response(err),
    };
    // 归属分类 / 标签必须存在，避免写入孤儿关系。
    for term_id in &input.terms {
        match state.repo.get_term_by_id(*term_id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "归属分类或标签不存在" })),
                )
                    .into_response();
            }
            Err(err) => return repo_error_response(err),
        }
    }
    let request = build_post_write_from_quick(&existing, &input);
    match state.repo.update_post(id, &request).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "quick-edited" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// `EMPTY_TRASH_DAYS=0` 表示禁用回收站（对齐 WP `wp_trash_post()` 的前置判断）。
///
/// WP 的 `wp_trash_post()` 在 `EMPTY_TRASH_DAYS` 为 0 时直接转 `wp_delete_post( $post_id, true )`，
/// 不产生 `trash` 状态；本项目沿用同一语义，判定抽成纯函数便于单测。
const fn recycle_bin_enabled(empty_trash_days: i64) -> bool {
    empty_trash_days > 0
}

/// 按站点配置执行「移入回收站」：回收站启用时置 `trash`，禁用（`EMPTY_TRASH_DAYS=0`）时永久删除。
///
/// 返回实际操作（`trashed` / `deleted`），供接口回显与批量统计区分。
async fn trash_or_delete_post(state: &AppState, post_id: i64) -> RepoResult<&'static str> {
    if recycle_bin_enabled(state.empty_trash_days) {
        state.repo.trash_post(post_id).await?;
        Ok("trashed")
    } else {
        state.repo.delete_post_permanently(post_id).await?;
        Ok("deleted")
    }
}

async fn api_admin_post_trash(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match trash_or_delete_post(&state, id).await {
        Ok(status) => Json(serde_json::json!({ "id": id, "status": status })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_post_restore(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.restore_post(id).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "restored" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 回滚修订快照：还原前先留当前版本快照，再把快照全量内容复制回主文章，303 回编辑页。
async fn api_admin_post_revision_restore(
    State(state): State<AppState>,
    Path((id, rev_id)): Path<(i64, i64)>,
) -> Response {
    match state.repo.restore_revision(id, rev_id).await {
        Ok(()) => Redirect::to(&format!("/admin/posts/{id}/edit")).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_post_sticky(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.set_sticky(id, true).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "sticky" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_post_unsticky(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.set_sticky(id, false).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "unsticky" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_post_delete(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.delete_post_permanently(id).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "deleted" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct AdminTermQuery {
    taxonomy: Option<String>,
}

async fn api_admin_term_list(
    State(state): State<AppState>,
    Query(query): Query<AdminTermQuery>,
) -> Response {
    match state.repo.list_admin_terms(query.taxonomy.as_deref()).await {
        Ok(terms) => {
            Json(serde_json::json!({ "count": terms.len(), "terms": terms })).into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

async fn admin_term_list_page(
    State(state): State<AppState>,
    Query(query): Query<AdminTermQuery>,
) -> Response {
    let taxonomy = query.taxonomy.clone();
    match state.repo.list_admin_terms(taxonomy.as_deref()).await {
        Ok(terms) => Html(render_admin_term_list(taxonomy.as_deref(), &terms)).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_term_new_page() -> Response {
    Html(render_admin_term_form(None, None)).into_response()
}

async fn admin_term_edit_page(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.get_term_by_id(id).await {
        Ok(Some(term)) => Html(render_admin_term_form(Some(&term), None)).into_response(),
        Ok(None) => not_found_html("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_term_create(
    State(state): State<AppState>,
    Json(request): Json<TermWriteRequest>,
) -> Response {
    match state.repo.upsert_term(&request).await {
        Ok(id) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "status": "created" })),
        )
            .into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_term_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<TermWriteRequest>,
) -> Response {
    match state.repo.get_term_by_id(id).await {
        Ok(Some(_)) => match state.repo.update_term(id, &request).await {
            Ok(()) => Json(serde_json::json!({ "id": id, "status": "updated" })).into_response(),
            Err(err) => repo_error_response(err),
        },
        Ok(None) => not_found_json("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_term_delete(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.get_term_by_id(id).await {
        Ok(Some(_)) => match state.repo.delete_term(id).await {
            Ok(()) => Json(serde_json::json!({ "id": id, "status": "deleted" })).into_response(),
            Err(err) => repo_error_response(err),
        },
        Ok(None) => not_found_json("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

/// 后台用户角色选项（单站点单角色，对齐 WP 角色名；显示名仅用于后台渲染）。
const USER_ROLES: [(&str, &str); 5] = [
    ("administrator", "管理员"),
    ("editor", "编辑"),
    ("author", "作者"),
    ("contributor", "投稿者"),
    ("subscriber", "订阅者"),
];

/// 角色名 → 后台显示名；未知角色原样回显。
fn role_label(role: &str) -> &str {
    USER_ROLES
        .iter()
        .find(|(r, _)| *r == role)
        .map(|(_, label)| *label)
        .unwrap_or(role)
}

/// 归一化表单提交的角色；空 / 非法回退 `subscriber`（无后台能力）。
fn normalize_form_role(raw: Option<&str>) -> String {
    let raw = raw.unwrap_or_default().trim();
    if USER_ROLES.iter().any(|(r, _)| *r == raw) {
        raw.to_string()
    } else {
        "subscriber".to_string()
    }
}

/// 轻量邮箱校验：含 `@`、本地与域名段非空、域名含点且不含空白。
fn valid_user_email(email: &str) -> bool {
    let email = email.trim();
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains(' ') && domain.contains('.')
}

async fn api_admin_user_list(
    State(state): State<AppState>,
    Query(query): Query<AdminUserQuery>,
) -> Response {
    let filter = query.to_filter();
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * USER_PER_PAGE;
    let total = match state.repo.count_users_filtered(&filter).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    match state
        .repo
        .list_users_filtered(&filter, USER_PER_PAGE, offset)
        .await
    {
        Ok(users) => {
            let total_pages = (total + USER_PER_PAGE - 1) / USER_PER_PAGE.max(1);
            Json(serde_json::json!({
                "count": users.len(),
                "total": total,
                "page": page,
                "per_page": USER_PER_PAGE,
                "total_pages": total_pages,
                "users": users,
            }))
            .into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

async fn admin_user_list_page(
    State(state): State<AppState>,
    Query(query): Query<AdminUserQuery>,
) -> Response {
    let filter = query.to_filter();
    let suffix = query.pagination_suffix();
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * USER_PER_PAGE;
    let total = match state.repo.count_users_filtered(&filter).await {
        Ok(total) => total,
        Err(err) => return repo_error_response(err),
    };
    match state
        .repo
        .list_users_filtered(&filter, USER_PER_PAGE, offset)
        .await
    {
        Ok(users) => {
            let total_pages = (total + USER_PER_PAGE - 1) / USER_PER_PAGE.max(1);
            if let Some(response) =
                admin_page_overflow_redirect("/admin/users", page, total_pages, &suffix)
            {
                return response;
            }
            // 内容接收者候选：全部用户（含当前页之外的），供删除表单选择归属。
            let all_users = state.repo.list_admin_users().await.unwrap_or_default();
            Html(render_admin_user_list(
                &users,
                &filter,
                &all_users,
                page,
                total,
                total_pages,
                &suffix,
            ))
            .into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

/// 删除后台用户（G-11）：支持把其内容转移给另一用户，`reassign_to` 缺省时内容保留为无主。
///
/// 保护口径：不能删除当前登录账号，不能删除主管理员（ID=1）。
async fn api_admin_user_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Some(current) = state.auth.session_user(&headers)
        && current.id == id
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "不能删除当前登录账号" })),
        )
            .into_response();
    }
    if id == 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "主管理员账号不可删除" })),
        )
            .into_response();
    }
    let reassign_to = form
        .get("reassign_to")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value > 0);
    match state.repo.delete_user(id, reassign_to).await {
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(RepoError::NotFound(message)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::InvalidInput(message)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 个人资料自助页（G-12）：任何已登录后台账号都能维护自己的显示名 / 邮箱 / 元数据 / 口令，
/// 不走 `ManageUsers` 能力门禁。
async fn admin_profile_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(current) = state.auth.session_user(&headers) else {
        return Redirect::to("/admin/login").into_response();
    };
    match state.repo.list_admin_users().await {
        Ok(users) => match users.into_iter().find(|user| user.id == current.id) {
            Some(user) => {
                let saved = query
                    .get("saved")
                    .map(|value| value == "1")
                    .unwrap_or(false);
                Html(render_admin_profile(&user, saved)).into_response()
            }
            None => not_found_html("未找到当前用户"),
        },
        Err(err) => repo_error_response(err),
    }
}

/// 个人资料提交：邮箱查重排除自己，改口令必须校验当前密码（对齐 WP 个人资料页）。
async fn admin_profile_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(current) = state.auth.session_user(&headers) else {
        return Redirect::to("/admin/login").into_response();
    };
    let field = |name: &str| {
        form.get(name)
            .map(|value| value.trim().to_string())
            .unwrap_or_default()
    };
    let display_name = field("display_name");
    let email = field("user_email");
    let nickname = field("nickname");
    let first_name = field("first_name");
    let last_name = field("last_name");
    let description = field("description");
    let new_password = form.get("new_password").cloned().unwrap_or_default();
    let current_password = form.get("current_password").cloned().unwrap_or_default();
    let confirm_password = form.get("confirm_password").cloned().unwrap_or_default();

    if display_name.is_empty() {
        return profile_error_page("显示名不能为空");
    }
    if !valid_user_email(&email) {
        return profile_error_page("邮箱格式不正确");
    }

    let users = match state.repo.list_admin_users().await {
        Ok(users) => users,
        Err(err) => return repo_error_response(err),
    };
    let email_owner = users
        .iter()
        .find(|user| user.id != current.id && user.user_email.eq_ignore_ascii_case(&email));
    if email_owner.is_some() {
        return profile_error_page("该邮箱已被其他账号占用");
    }

    let mut password_hash = None;
    if !new_password.is_empty() {
        if new_password != confirm_password {
            return profile_error_page("两次输入的新密码不一致");
        }
        let credential = match state
            .repo
            .admin_credentials_by_login(&current.user_login)
            .await
        {
            Ok(Some(credential)) => credential,
            Ok(None) => return profile_error_page("当前账号不存在"),
            Err(err) => return repo_error_response(err),
        };
        if !verify_wp_password(&current_password, &credential.user_pass) {
            return profile_error_page("当前密码不正确");
        }
        match hash_wp_password(&new_password) {
            Some(hash) => password_hash = Some(hash),
            None => return profile_error_page("新密码过长，无法保存"),
        }
    }

    let update = AdminUserUpdate {
        display_name,
        user_email: email,
        // 个人资料页不改角色；`None` 表示沿用现有能力集。
        roles: None,
        password_hash,
        nickname,
        first_name,
        last_name,
        description,
    };
    match state.repo.update_admin_user(current.id, &update).await {
        Ok(true) => Redirect::to("/admin/profile?saved=1").into_response(),
        Ok(false) => not_found_html("未找到当前用户"),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_user_new_page() -> Response {
    Html(render_admin_user_form(None)).into_response()
}

async fn admin_user_edit_page(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.list_admin_users().await {
        Ok(users) => match users.into_iter().find(|u| u.id == id) {
            Some(user) => Html(render_admin_user_form(Some(&user))).into_response(),
            None => not_found_html("未找到用户"),
        },
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_user_create(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let login = form
        .get("user_login")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let email = form
        .get("user_email")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let display_name = form
        .get("display_name")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let role = normalize_form_role(form.get("role").map(|v| v.as_str()));
    let password = form.get("password").cloned().unwrap_or_default();

    if login.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "登录名不能为空" })),
        )
            .into_response();
    }
    if !valid_user_email(&email) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "邮箱格式不正确" })),
        )
            .into_response();
    }
    if password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "密码不能为空" })),
        )
            .into_response();
    }
    let Some(password_hash) = hash_wp_password(&password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "密码哈希生成失败" })),
        )
            .into_response();
    };
    let display_name = if display_name.is_empty() {
        login.clone()
    } else {
        display_name
    };
    let input = NewAdminUser {
        user_login: login,
        user_email: email,
        display_name,
        password_hash,
        roles: vec![role],
    };
    match state.repo.create_admin_user(&input).await {
        Ok(_) => Redirect::to("/admin/users").into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 公开注册表单页（不挂后台能力门）。
async fn public_register_page() -> Response {
    Html(render_register_page(None)).into_response()
}

/// 公开注册提交：最小字段集，角色固定 subscriber，不自动登录、不发激活邮件。
async fn api_public_register(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    // G-08（Q20 方案①）：同一 IP 在配额窗口内限制注册次数，超限 429 并给出 Retry-After。
    let client_ip = client_ip_of(&addr, &headers, &state.trusted_proxies);
    if let Some(retry) = state
        .limiter
        .check(ratelimit::BUCKET_REGISTER, &client_ip)
        .retry_after_secs()
    {
        return too_many_requests_json(retry, "注册请求过于频繁，请稍后再试");
    }
    let login = form
        .get("user_login")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let email = form
        .get("user_email")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let display_name = form
        .get("display_name")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let password = form.get("password").cloned().unwrap_or_default();

    if login.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_register_page(Some("登录名不能为空"))),
        )
            .into_response();
    }
    if !valid_user_email(&email) {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_register_page(Some("邮箱格式不正确"))),
        )
            .into_response();
    }
    if password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_register_page(Some("密码不能为空"))),
        )
            .into_response();
    }
    let Some(password_hash) = hash_wp_password(&password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "密码哈希生成失败" })),
        )
            .into_response();
    };
    let display_name = if display_name.is_empty() {
        login.clone()
    } else {
        display_name
    };
    let input = NewAdminUser {
        user_login: login,
        user_email: email,
        display_name,
        password_hash,
        roles: vec!["subscriber".to_string()],
    };
    match state.repo.create_admin_user(&input).await {
        Ok(_) => {
            notify_new_user_registered(&state, &input).await;
            Redirect::to("/admin/login").into_response()
        }
        Err(RepoError::Conflict(message)) => (
            StatusCode::CONFLICT,
            Html(render_register_page(Some(&message))),
        )
            .into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 新用户注册后通知站点管理员（G-14，对齐 WP `wp_new_user_notification( $id, null, 'admin' )`）。
///
/// 收件人取站点 `admin_email`；为空或通知失败都不影响注册结果，只记 warning。
async fn notify_new_user_registered(state: &AppState, input: &NewAdminUser) {
    let Ok(options) = state.repo.site_options().await else {
        return;
    };
    let recipient = options.admin_email.trim();
    if recipient.is_empty() {
        return;
    }
    let home = options.home.trim().trim_end_matches('/');
    let admin_url = if home.is_empty() {
        "/admin/users".to_string()
    } else {
        format!("{}/admin/users", home)
    };
    let mail = build_new_user_notify(
        &options.title,
        &input.user_login,
        &input.user_email,
        &admin_url,
        recipient,
    );
    if let Err(err) = state.mailer.send(&mail).await {
        tracing::warn!(error = %err, "新用户注册通知邮件发送失败");
    }
}

fn render_register_page(error: Option<&str>) -> String {
    let error_html = match error {
        Some(message) => {
            format!(
                "<p class=\"error\" style=\"color:#b00\">{}</p>",
                html_escape(message)
            )
        }
        None => String::new(),
    };
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>注册账号</title>
<style>body{{max-width:360px;margin:64px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0 4px}}input{{width:100%;box-sizing:border-box}}button{{margin-top:16px;width:100%}}.error{{margin:8px 0}}</style>
<body>
<h1>注册账号</h1>
{error_html}
<form method="post" action="/api/register">
<label for="user_login">登录名</label><input id="user_login" name="user_login" autocomplete="username" required>
<label for="user_email">邮箱</label><input id="user_email" name="user_email" type="email" autocomplete="email" required>
<label for="display_name">显示名（可选）</label><input id="display_name" name="display_name" autocomplete="name">
<label for="password">密码</label><input id="password" name="password" type="password" autocomplete="new-password" required>
<button type="submit">注册</button>
</form>
<p><a href="/admin/login">返回登录</a></p>
</body></html>"#,
    )
}

/// 当前 Unix 时间戳（秒），用于重置令牌有效期在 Rust 侧比对。
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 令牌是否仍在有效期内：过期时间戳严格大于当前秒时间方为有效。
fn reset_token_is_valid(expires_at: i64, now: i64) -> bool {
    expires_at > now
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct ResetQuery {
    token: Option<String>,
}

/// 公开找回密码表单页（不挂后台能力门）。
async fn public_forgot_page() -> Response {
    Html(render_forgot_page(None)).into_response()
}

/// 公开找回密码提交：按登录名或邮箱命中用户后落一次性令牌并发重置邮件；
/// 账号不存在时返回与命中时一致的提示，避免按响应枚举账号。
async fn api_forgot_request(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    // G-08（Q20 方案①）：找回密码会触发外发邮件，按 IP 限制请求频次防邮件轰炸。
    let client_ip = client_ip_of(&addr, &headers, &state.trusted_proxies);
    if let Some(retry) = state
        .limiter
        .check(ratelimit::BUCKET_FORGOT, &client_ip)
        .retry_after_secs()
    {
        return too_many_requests_html(retry, "找回密码请求过于频繁，请稍后再试");
    }
    let login_or_email = form
        .get("login_or_email")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if login_or_email.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_forgot_page(Some("请填写登录名或邮箱"))),
        )
            .into_response();
    }

    let user = match state.repo.find_reset_user(&login_or_email).await {
        Ok(found) => found,
        Err(err) => {
            error!(error = %err, "forgot password lookup failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_forgot_page(Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };

    // 账号不存在或邮箱为空：不发邮件，仍返回统一提示，避免泄露账号是否存在。
    let Some(user) = user.filter(|u| !u.user_email.is_empty()) else {
        return Html(render_forgot_page(Some(
            "如果该账号存在，找回密码邮件已发送，请查收邮箱。",
        )))
        .into_response();
    };

    let token = new_reset_token();
    let expires_at = now_unix_secs() + RESET_TOKEN_TTL_SECS;
    if let Err(err) = state
        .repo
        .create_reset_token(user.id, &token, expires_at)
        .await
    {
        error!(error = %err, "failed to persist reset token");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(render_forgot_page(Some("服务器写入数据失败"))),
        )
            .into_response();
    }

    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => {
            error!(error = %err, "failed to load site options for reset link");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_forgot_page(Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };
    let home = options.home.trim().trim_end_matches('/');
    let reset_url = format!("{}/reset-password?token={}", home, token);
    let mail = build_reset_password_notify(&options.title, &reset_url, &user.user_email);
    if let Err(err) = state.mailer.send(&mail).await {
        // 邮件通道失败不阻断请求：令牌已落库，后续可凭有效令牌再次走重置链路。
        tracing::warn!(error = %err, "找回密码邮件发送失败");
    }

    Html(render_forgot_page(Some(
        "如果该账号存在，找回密码邮件已发送，请查收邮箱。",
    )))
    .into_response()
}

/// 公开重置密码页：按链接中的令牌校验有效性，有效则渲染新密码表单。
async fn public_reset_page(
    State(state): State<AppState>,
    Query(query): Query<ResetQuery>,
) -> Response {
    let Some(token) = query.token.filter(|t| !t.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(None, Some("重置令牌缺失或无效"))),
        )
            .into_response();
    };
    let now = now_unix_secs();
    let record = match state.repo.take_reset_token(&token).await {
        Ok(record) => record,
        Err(err) => {
            error!(error = %err, "failed to read reset token");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_reset_page(None, Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };
    let Some(record) = record.filter(|r| reset_token_is_valid(r.expires_at, now)) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(
                None,
                Some("令牌无效或已过期，请重新发起找回密码"),
            )),
        )
            .into_response();
    };
    Html(render_reset_page(Some(&record.token), None)).into_response()
}

/// 公开重置密码提交：校验令牌一次性且有效，更新口令后作废令牌。
async fn api_reset_submit(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let token = form.get("token").cloned().unwrap_or_default();
    let password = form.get("password").cloned().unwrap_or_default();
    let password2 = form.get("password2").cloned().unwrap_or_default();

    if token.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(None, Some("令牌无效或已失效"))),
        )
            .into_response();
    }
    if password.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(Some(&token), Some("密码不能为空"))),
        )
            .into_response();
    }
    if password != password2 {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(
                Some(&token),
                Some("两次输入的密码不一致"),
            )),
        )
            .into_response();
    }

    let now = now_unix_secs();
    let record = match state.repo.take_reset_token(&token).await {
        Ok(record) => record,
        Err(err) => {
            error!(error = %err, "failed to read reset token on submit");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_reset_page(None, Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };
    let Some(record) = record.filter(|r| reset_token_is_valid(r.expires_at, now)) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_reset_page(
                None,
                Some("令牌无效或已过期，请重新发起找回密码"),
            )),
        )
            .into_response();
    };

    let Some(password_hash) = hash_wp_password(&password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(render_reset_page(Some(&token), Some("密码哈希生成失败"))),
        )
            .into_response();
    };

    if let Err(err) = state
        .repo
        .update_user_password_hash(record.user_id, &password_hash)
        .await
    {
        error!(error = %err, "failed to update password hash");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(render_reset_page(Some(&token), Some("服务器写入数据失败"))),
        )
            .into_response();
    }
    if let Err(err) = state.repo.consume_reset_token(&token).await {
        error!(error = %err, "failed to consume reset token");
    }
    Redirect::to("/admin/login").into_response()
}

fn render_forgot_page(message: Option<&str>) -> String {
    let message_html = match message {
        Some(message) => format!(
            "<p class=\"notice\" style=\"color:#066\">{}</p>",
            html_escape(message)
        ),
        None => String::new(),
    };
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>找回密码</title>
<style>body{{max-width:360px;margin:64px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0 4px}}input{{width:100%;box-sizing:border-box}}button{{margin-top:16px;width:100%}}.notice{{margin:8px 0}}</style>
<body>
<h1>找回密码</h1>
{message_html}
<form method="post" action="/api/forgot-password">
<label for="login_or_email">登录名或邮箱</label><input id="login_or_email" name="login_or_email" autocomplete="username" required>
<button type="submit">发送找回邮件</button>
</form>
<p><a href="/admin/login">返回登录</a></p>
</body></html>"#,
    )
}

fn render_reset_page(token: Option<&str>, message: Option<&str>) -> String {
    let message_html = match message {
        Some(message) => format!(
            "<p class=\"error\" style=\"color:#b00\">{}</p>",
            html_escape(message)
        ),
        None => String::new(),
    };
    let token_value = token.unwrap_or_default();
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>设置新密码</title>
<style>body{{max-width:360px;margin:64px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0 4px}}input{{width:100%;box-sizing:border-box}}button{{margin-top:16px;width:100%}}.error{{margin:8px 0}}</style>
<body>
<h1>设置新密码</h1>
{message_html}
<form method="post" action="/api/reset-password">
<input type="hidden" name="token" value="{token_value}">
<label for="password">新密码</label><input id="password" name="password" type="password" autocomplete="new-password" required>
<label for="password2">确认新密码</label><input id="password2" name="password2" type="password" autocomplete="new-password" required>
<button type="submit">保存新密码</button>
</form>
<p><a href="/admin/login">返回登录</a></p>
</body></html>"#,
    )
}

async fn api_admin_user_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let display_name = form
        .get("display_name")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let email = form
        .get("user_email")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let role = normalize_form_role(form.get("role").map(|v| v.as_str()));
    let password = form.get("password").cloned().unwrap_or_default();
    let nickname = form
        .get("nickname")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let first_name = form
        .get("first_name")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let last_name = form
        .get("last_name")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let description = form
        .get("description")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();

    if display_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "显示名不能为空" })),
        )
            .into_response();
    }
    if !valid_user_email(&email) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "邮箱格式不正确" })),
        )
            .into_response();
    }
    let password_hash = match password.is_empty() {
        true => None,
        false => match hash_wp_password(&password) {
            Some(hash) => Some(hash),
            None => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "密码哈希生成失败" })),
                )
                    .into_response();
            }
        },
    };
    let input = AdminUserUpdate {
        display_name,
        user_email: email,
        roles: Some(vec![role]),
        password_hash,
        nickname,
        first_name,
        last_name,
        description,
    };
    match state.repo.update_admin_user(id, &input).await {
        Ok(true) => Redirect::to("/admin/users").into_response(),
        Ok(false) => not_found_json("未找到用户"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_admin_settings_get(State(state): State<AppState>) -> Response {
    match state.repo.site_options().await {
        Ok(options) => Json(options).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn admin_settings_page(State(state): State<AppState>) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let pages = match state.repo.list_pages().await {
        Ok(pages) => pages,
        Err(err) => return repo_error_response(err),
    };
    Html(render_settings_page(&options, &pages)).into_response()
}

async fn api_admin_settings_save(
    State(state): State<AppState>,
    Json(request): Json<SettingsWriteRequest>,
) -> Response {
    match state.repo.save_site_settings(&request).await {
        Ok(()) => Json(serde_json::json!({ "status": "saved" })).into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_post_list(State(state): State<AppState>, Query(page): Query<ListQuery>) -> Response {
    match build_list(&state, page).await {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => repo_error_response(err),
    }
}

/// 首页分发：`show_on_front=page` 且配置了可公开页面时渲染静态首页，否则回退文章列表。
async fn front_page(State(state): State<AppState>, Query(search): Query<ListQuery>) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    if options.show_on_front == "page" && options.page_on_front > 0 {
        // WP `WP_Query::parse_query()` 在静态首页把 `paged` 改写成 `page`（页面自身
        // `<!--nextpage-->` 分页），`redirect_canonical()` 再据此把 `?page=N` 规范化到
        // `/page/N/`；这里保持同一跳转，再由 [`front_paged_page`] 判定内容是否存在。
        if search.has_page_query() && search.resolved_page() > 1 {
            return moved_permanently(&util::page_path("/", search.resolved_page()));
        }
        match state.repo.get_post_by_id(options.page_on_front).await {
            Ok(Some(page)) if util::is_published_page(&page.post_type, &page.status) => {
                return Html(render_page(&page)).into_response();
            }
            Ok(_) => {}
            Err(err) => return repo_error_response(err),
        }
    }
    article_list_page(State(state), Query(search)).await
}

async fn article_list_page(
    State(state): State<AppState>,
    Query(search): Query<ListQuery>,
) -> Response {
    if let Some(response) = paged_query_redirect("/", &search) {
        return response;
    }
    render_article_list(&state, search).await
}

/// 首页文章列表的实际渲染。与 [`article_list_page`] 分开，避免
/// `/page/N/` 处理器把自身构造的 `paged` 又当成「查询串形态」再跳一次（会成环）。
async fn render_article_list(state: &AppState, search: ListQuery) -> Response {
    match build_list(state, search).await {
        Ok(payload) => {
            // WP `handle_404()`：分页请求没命中文章即 404（首屏空结果仍 200）。
            if paged_out_of_range(&payload) {
                return not_found_html("这一页没有文章");
            }
            let site = payload["site"].as_object().cloned().unwrap_or_default();
            let title = site
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("WordPress Rust Demo");
            let tagline = site
                .get("tagline")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let date_format = site
                .get("date_format")
                .and_then(|v| v.as_str())
                .unwrap_or("Y-m-d");
            let time_format = site
                .get("time_format")
                .and_then(|v| v.as_str())
                .unwrap_or("H:i");
            let posts = payload["posts"].as_array().cloned().unwrap_or_default();
            let offset_minutes = site_offset_minutes(state).await;

            let mut rows = String::new();
            for post in posts {
                let title = post["title"].as_str().unwrap_or_default();
                let excerpt = post["excerpt"].as_str().unwrap_or_default();
                let author = post["author"].as_str().unwrap_or_default();
                // payload 的 date 已是站点本地时间；页面统一从 date_gmt（UTC）换算，避免二次偏移。
                let date = post["date_gmt"].as_str().unwrap_or_default();
                let formatted_date =
                    date_fmt::format_datetime(date, offset_minutes, date_format, time_format);
                let url = post["url"].as_str().unwrap_or_default();
                let comment_count = post["comment_count"].as_i64().unwrap_or_default();
                // 文章格式（G-21）：列表项容器带 `format-{slug}`，对齐 `get_post_class()`。
                let format = post["format"]
                    .as_str()
                    .map(post_format::normalize)
                    .unwrap_or_else(|| post_format::STANDARD.to_string());
                let format_meta = if format == post_format::STANDARD {
                    String::new()
                } else {
                    format!(" · 格式：{}", html_escape(post_format::label(&format)))
                };
                rows.push_str(&format!(
                    r#"<article class="post format-{format}">
  <h2><a href="{}">{}</a></h2>
  <p class="meta">{} · {} · {} 条评论{}</p>
  <p>{}</p>
</article>"#,
                    html_escape(url),
                    html_escape(title),
                    html_escape(author),
                    html_escape(&formatted_date),
                    comment_count,
                    format_meta,
                    html_escape(excerpt)
                ));
            }

            if rows.is_empty() {
                rows = "<p>没有匹配文章。</p>".to_string();
            }

            let page = payload["page"].as_i64().unwrap_or(1);
            let total_pages = payload["total_pages"].as_i64().unwrap_or(1);
            let search = payload["search"].as_str().unwrap_or_default();
            let pagination = util::render_archive_pagination(page, total_pages, search, "/", "s");

            let body = format!(
                r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <title>{title}</title>
  <style>
    body {{ max-width: 760px; margin: 40px auto; padding: 0 16px; font-family: system-ui, sans-serif; }}
    .meta {{ color: #666; font-size: 14px; }}
    article {{ border-bottom: 1px solid #eee; padding: 20px 0; }}
    a {{ color: #111; text-decoration: none; }}
    .pagination {{ margin-top: 24px; display: flex; gap: 16px; }}
  </style>
</head>
<body>
  <header>
    <h1>{title}</h1>
    <p>{tagline}</p>
  </header>
  <main>{rows}</main>
  {pagination}
</body>
</html>"#,
                title = html_escape(title),
                tagline = html_escape(tagline),
                rows = rows,
                pagination = pagination
            );
            (StatusCode::OK, Html(body)).into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

/// 302 临时跳转（WP 后台 `wp_redirect()` 默认状态码）。
fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// 后台列表页码越界时的兜底：WP `WP_List_Table::set_pagination_args()` 会
/// `wp_redirect( add_query_arg( 'paged', $total_pages ) )`，即 302 回最后一页。
/// `suffix` 是已编码的筛选串（带前导 `&`），保证跳转后筛选条件不丢。
fn admin_page_overflow_redirect(
    base: &str,
    page: i64,
    total_pages: i64,
    suffix: &str,
) -> Option<Response> {
    util::admin_paged_overflow_location(base, page, total_pages, suffix)
        .map(|location| found(&location))
}

/// WP `handle_404()` 的口径：**只有首屏**的空结果才放行 200（首页、搜索、空归档）；
/// 分页请求（`is_paged()`）没命中任何文章一律 404 —— 注释原文
/// “We will 404 for paged queries, as no posts were found.”
fn paged_out_of_range(payload: &serde_json::Value) -> bool {
    let page = payload["page"].as_i64().unwrap_or(1).max(1);
    let total_pages = payload["total_pages"].as_i64().unwrap_or(1).max(1);
    page > total_pages
}

/// 术语 / 作者 / 日期归档列表的统一出口：越界页 404，其余渲染列表。
fn term_list_response(payload: &serde_json::Value, offset_minutes: i32) -> Response {
    if paged_out_of_range(payload) {
        return not_found_html("这一页没有文章");
    }
    Html(render_term_list(payload, offset_minutes)).into_response()
}

/// 301 永久移动。前台地址规范化统一走这个（与 WP `redirect_canonical` 的 301 同口径）。
fn moved_permanently(location: &str) -> Response {
    let mut response = StatusCode::MOVED_PERMANENTLY.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// `?page=N` / `?paged=N` 到 `/page/N/` 的 301（`docs/17` G-24 附带）：
/// 前台归档只认 WP 的路径形态，查询串形态保留兼容跳转，避免旧链接直接 404。
///
/// 只在 `N > 1` 时跳转——首页 `?page=1` 与不带参数等价，做 301 反而多一次往返。
fn paged_query_redirect(base_path: &str, query: &ListQuery) -> Option<Response> {
    let page = query.resolved_page();
    if !query.has_page_query() || page <= 1 {
        return None;
    }
    let mut target = util::page_path(base_path, page);
    let search = query.search.as_deref().unwrap_or_default().trim();
    if !search.is_empty() {
        target.push_str(&format!("?s={}", util::url_encode(search)));
    }
    Some(moved_permanently(&target))
}

/// 首页 / 搜索页第 N 页：`/page/N/`，对齐 WP `get_pagenum_link()` 的首页分页形态。
async fn front_paged_page(
    State(state): State<AppState>,
    Path(n): Path<i64>,
    Query(mut search): Query<ListQuery>,
) -> Response {
    if n <= 1 {
        return moved_permanently("/");
    }
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    // WP：静态首页的 `/page/N/` 归为「该页面自身分页」（`paged` 被改写成 `page`），
    // `handle_404()` 判定正文没有 `<!--nextpage-->` 时直接 404。本项目未实现多页文章
    // （`<!--nextpage-->`），因此这条路径一律 404，而不是渲染文章列表。
    if options.show_on_front == "page" && options.page_on_front > 0 {
        return not_found_html("这一页没有内容");
    }
    search.page = None;
    search.paged = Some(n);
    render_article_list(&state, search).await
}

/// 归档第 N 页：`/category/x/page/2/`、`/tag/x/page/2/`、`/author/x/page/2/`、`/2027/01/page/2/`、
/// `/2027/01/02/page/2/`（日归档 + 分页共 5 段，由固定链接兜底转进来）。
async fn archive_paged_page(
    State(state): State<AppState>,
    Path((base, slug, n)): Path<(String, String, i64)>,
    Query(query): Query<ListQuery>,
) -> Response {
    render_archive_page(&state, &[base.as_str(), slug.as_str()], n, query).await
}

/// 归档分页的实际渲染。`base_segments` 是分页后缀之前的归档路径段（2 段术语/作者/年月归档、
/// 3 段年月日归档），`n` 为页码。
async fn render_archive_page(
    state: &AppState,
    base_segments: &[&str],
    n: i64,
    query: ListQuery,
) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let base_path = match util::date_archive_from_segments(base_segments) {
        Some(archive) => archive.canonical_path(),
        None => format!("/{}", base_segments.join("/")),
    };
    if n <= 1 {
        return moved_permanently(&util::page_path(&base_path, 1));
    }
    let paged = ListQuery {
        page: None,
        paged: Some(n),
        search: query.search,
    };
    if let [base, slug] = base_segments
        && *base == "author"
    {
        return match build_author_list(state, slug, paged).await {
            Ok(Some(payload)) => {
                let offset_minutes = site_offset_minutes(state).await;
                term_list_response(&payload, offset_minutes)
            }
            Ok(None) => not_found_html("未找到作者"),
            Err(err) => repo_error_response(err),
        };
    }
    if let Some(response) =
        date_archive_fallback(state, &options, base_segments, paged.clone()).await
    {
        return response;
    }
    let taxonomy = match base_segments {
        [base, _] if *base == options.category_base => "category",
        [base, _] if *base == options.tag_base => "post_tag",
        _ => return not_found_html("未找到分类或标签"),
    };
    let slug = base_segments[1];
    match build_term_list(state, taxonomy, slug, paged).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(state).await;
            term_list_response(&payload, offset_minutes)
        }
        Ok(None) => not_found_html("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

/// 文章详情入口：先按 `publish` 解析，未命中再看私密文章（作者本人 / 编辑及以上可见）。
async fn build_detail_visible(
    state: &AppState,
    slug: &str,
    comment_page: i64,
    viewer: Option<&models::AdminUser>,
) -> RepoResult<(SiteOptions, Option<PostDetail>)> {
    let (options, detail) = build_detail(state, slug, comment_page).await?;
    if detail.is_some() {
        return Ok((options, detail));
    }
    build_private_detail(state, slug, comment_page, viewer).await
}

async fn api_post_detail(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    let viewer = state.auth.session_user(&headers);
    match build_detail_visible(&state, &slug, 1, viewer.as_ref()).await {
        Ok((_, Some(detail))) => {
            // 受保护文章（G-20）：未通过口令时正文 / 摘要 / 评论一律不下发，只给 `password_required`。
            let locked = match post_password_still_required(&state, detail.id, &headers).await {
                Ok(locked) => locked,
                Err(err) => return repo_error_response(err),
            };
            let detail = if locked {
                let mut masked = detail.clone();
                masked.content.clear();
                masked.excerpt.clear();
                masked.comments.clear();
                masked.password_required = true;
                masked
            } else {
                detail
            };
            Json(detail).into_response()
        }
        Ok((_, None)) => not_found_json("未找到文章"),
        Err(err) => repo_error_response(err),
    }
}

async fn article_detail_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(notice): Query<CommentNoticeQuery>,
    headers: HeaderMap,
) -> Response {
    let comment_page = notice.comment_page.unwrap_or(1);
    let viewer = state.auth.session_user(&headers);
    match build_detail_visible(&state, &slug, comment_page, viewer.as_ref()).await {
        Ok((options, Some(detail))) => {
            match render_detail_page(&state, &options, &detail, &notice, &headers).await {
                Ok(response) => response,
                Err(err) => repo_error_response(err),
            }
        }
        Ok((_, None)) => not_found_html("未找到文章"),
        Err(err) => repo_error_response(err),
    }
}

/// 详情页统一出口（G-20）：受保护且未通过口令时只输出口令表单，否则输出正文与评论。
async fn render_detail_page(
    state: &AppState,
    options: &SiteOptions,
    detail: &PostDetail,
    notice: &CommentNoticeQuery,
    headers: &HeaderMap,
) -> RepoResult<Response> {
    if post_password_still_required(state, detail.id, headers).await? {
        return Ok(Html(render_password_gate(
            options,
            detail,
            notice.postpass_failed(),
        ))
        .into_response());
    }
    let offset_minutes = site_offset_minutes(state).await;
    Ok(Html(render_detail(
        options,
        detail,
        notice.is_awaiting(),
        notice.replyto,
        offset_minutes,
    ))
    .into_response())
}

/// 请求里的文章口令 Cookie（值只是派生哈希，不含明文）。
fn postpass_cookie(headers: &HeaderMap) -> Option<String> {
    auth::cookie_value(headers, POSTPASS_COOKIE).filter(|value| !value.is_empty())
}

/// 该文章是否仍需要口令（对齐 `post_password_required()`）：文章无口令永远不需要；
/// 携带的口令 Cookie 与该文章当前口令的派生值一致也不需要。
async fn post_password_still_required(
    state: &AppState,
    post_id: i64,
    headers: &HeaderMap,
) -> RepoResult<bool> {
    let password = state.repo.post_password(post_id).await?;
    if password.is_empty() {
        return Ok(false);
    }
    Ok(!postpass_cookie_matches(
        postpass_cookie(headers).as_deref(),
        &password,
    ))
}

/// 口令表单的 `redirect_to`：把文章绝对链接收敛成站内路径，只接受以 `/` 开头的单一斜杠路径。
fn postpass_redirect_path(home: &str, url: &str) -> String {
    let home = home.trim_end_matches('/');
    let path = if home.is_empty() {
        url
    } else {
        url.strip_prefix(home).unwrap_or(url)
    };
    if path.starts_with('/') && !path.starts_with("//") && !path.contains(['\r', '\n']) {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// 受保护文章的口令表单页（对齐 `get_the_password_form()` 的文案与形态，G-20）。
///
/// 只输出标题、作者、日期与表单：正文、摘要、评论都不渲染，避免受保护内容从源码泄漏。
fn render_password_gate(options: &SiteOptions, detail: &PostDetail, failed: bool) -> String {
    let formatted_date = date_fmt::format_datetime(
        &detail.date_gmt,
        site_time::offset_minutes(options.gmt_offset),
        &options.date_format,
        &options.time_format,
    );
    let invalid = if failed {
        r#"<div class="post-password-form-invalid-password" role="alert"><p>密码不正确。</p></div>"#
    } else {
        ""
    };
    let format_class = format!("format-{}", html_escape(&detail.format));
    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <title>受保护：{title}</title>
  <style>
    body {{ max-width: 760px; margin: 40px auto; padding: 0 16px; font-family: system-ui, sans-serif; }}
    .meta {{ color: #666; font-size: 14px; }}
    .post-password-form-invalid-password {{ color: #b32d2e; background: #fcf0f1; padding: 8px 12px; border-radius: 6px; }}
  </style>
</head>
<body>
  <article class="post-password-required format-{format_class}">
    <h1>受保护：{title}</h1>
    <p class="meta">{author} · {date}</p>
    <form action="/postpass" class="post-password-form" method="post">
      <input type="hidden" name="post_id" value="{post_id}">
      <input type="hidden" name="redirect_to" value="{redirect_to}">
      {invalid}
      <p>此内容受密码保护。要查看它，请在下面输入密码。</p>
      <p><label>密码：<input name="post_password" type="password" spellcheck="false" required size="20"></label>
      <button type="submit">进入</button></p>
    </form>
    <p><a href="/">返回文章列表</a></p>
  </article>
</body>
</html>"#,
        title = html_escape(&detail.title),
        author = html_escape(&detail.author),
        date = html_escape(&formatted_date),
        post_id = detail.id,
        redirect_to = html_escape(&postpass_redirect_path(&options.home, &detail.url)),
        invalid = invalid,
        format_class = format_class,
    )
}

/// 文章口令提交（对齐 `wp-login.php?action=postpass`，G-20 / Q23）：
/// 提交的口令与库内明文原样比较，通过则下发站点级口令 Cookie 并 303 回文章页；
/// 不通过则带 `postpass=fail` 回文章页，由表单区展示「密码不正确」。
async fn postpass_submit(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let redirect_to = form
        .get("redirect_to")
        .map(|value| value.trim().to_string())
        .filter(|value| value.starts_with('/') && !value.starts_with("//"))
        .unwrap_or_else(|| "/".to_string());
    let Some(post_id) = form
        .get("post_id")
        .and_then(|value| value.trim().parse::<i64>().ok())
    else {
        return Redirect::to(&redirect_to).into_response();
    };
    let password = match state.repo.post_password(post_id).await {
        Ok(password) => password,
        Err(err) => return repo_error_response(err),
    };
    let submitted = form
        .get("post_password")
        .map(|value| value.to_string())
        .unwrap_or_default();
    if password.is_empty() {
        return Redirect::to(&redirect_to).into_response();
    }
    if submitted != password {
        let separator = if redirect_to.contains('?') { '&' } else { '?' };
        return Redirect::to(&format!("{redirect_to}{separator}postpass=fail")).into_response();
    }
    let mut response = Redirect::to(&redirect_to).into_response();
    let cookie = format!(
        "{POSTPASS_COOKIE}={}; Path=/; Max-Age={POSTPASS_MAX_AGE_SECS}; SameSite=Lax",
        postpass_token(&password)
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// 前台访客评论提交：校验文章存在且开放评论后落库，303 回详情页。
async fn comment_submit(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let post = match state.repo.get_post_by_slug(&slug).await {
        Ok(Some(post)) => post,
        Ok(None) => return not_found_html("未找到文章"),
        Err(err) => return repo_error_response(err),
    };
    if post.comment_status != "open" {
        return (StatusCode::FORBIDDEN, Html("<p>评论已关闭。</p>")).into_response();
    }

    let author = form
        .get("author")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let content = form
        .get("content")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if author.is_empty() || content.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html("<p>姓名和评论内容不能为空。</p>"),
        )
            .into_response();
    }

    let email = form.get("email").map(|v| v.trim().to_string());
    let url = form.get("url").map(|v| v.trim().to_string());
    let parent_raw = form
        .get("comment_parent")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let parent_id = if parent_raw > 0 {
        match state.repo.comment_post_id(parent_raw).await {
            Ok(Some(pid)) if pid == post.id => parent_raw,
            Ok(_) => 0,
            Err(err) => return repo_error_response(err),
        }
    } else {
        0
    };
    let agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let xff = headers.get("X-Forwarded-For").and_then(|v| v.to_str().ok());
    let client_ip = util::resolve_client_ip(&addr.ip().to_string(), xff, &state.trusted_proxies);
    // G-08（Q20 方案①）：同一 IP 在 comment_flood_interval 窗口内只允许一条评论。
    if let Some(retry) = state
        .limiter
        .check(ratelimit::BUCKET_COMMENT, &client_ip)
        .retry_after_secs()
    {
        return too_many_requests_html(retry, &format!("评论提交过于频繁，请 {retry} 秒后再试。"));
    }
    let request = CommentWriteRequest {
        post_id: post.id,
        author,
        content,
        email,
        url,
        comment_ip: Some(client_ip),
        agent,
        user_id: 0,
        parent_id,
    };

    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let history = match state
        .repo
        .has_approved_comment_history(
            &request.author,
            request.email.as_deref().unwrap_or_default(),
        )
        .await
    {
        Ok(history) => history,
        Err(err) => return repo_error_response(err),
    };
    let hits_key = moderation_key_hit(
        &options.moderation_keys,
        &request.author,
        &request.content,
        request.email.as_deref().unwrap_or_default(),
        request.url.as_deref().unwrap_or_default(),
    );
    let hits_disallowed = disallowed_key_hit(
        &options.disallowed_keys,
        &request.author,
        request.email.as_deref().unwrap_or_default(),
        request.url.as_deref().unwrap_or_default(),
        &request.content,
        request.comment_ip.as_deref().unwrap_or_default(),
        request.agent.as_deref().unwrap_or_default(),
    );
    let link_count = count_comment_links(&request.content);
    // WP `check_comment()` 要求作者与邮箱均非空才进入「曾批准作者豁免」分支。
    let has_author_and_email = !request.author.trim().is_empty()
        && !request
            .email
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty();
    let verdict = decide_comment_verdict(
        options.comment_moderation,
        options.comment_previously_approved,
        history,
        has_author_and_email,
        hits_key,
        options.comment_max_links,
        link_count,
        hits_disallowed,
    );

    match state.repo.create_comment(&request, verdict).await {
        Ok(comment_id) => {
            send_comment_notification(&state, &options, &post, &request, verdict).await;
            // 自动批准（未开审核或历史豁免）时也要通知文章作者与被回复者，对齐 WP 在
            // `wp_new_comment()` 里直接调用 `wp_notify_postauthor()` 的时机。
            if verdict.counts_as_approved() {
                notify_comment_authors(&state, comment_id).await;
            }
            let target = if verdict.counts_as_approved() {
                format!("/posts/{}", slug)
            } else {
                format!("/posts/{}?comment=awaiting", slug)
            };
            Redirect::to(&target).into_response()
        }
        Err(err) => repo_error_response(err),
    }
}

/// 按评论判定结果与站点通知开关组装管理员邮件并交发送端口；收件人为空或开关关闭时不发信。
///
/// 一期发送端口为空实现，此处只完成决策与邮件构建，真实 SMTP 外发随通道切片后置。
async fn send_comment_notification(
    state: &AppState,
    options: &SiteOptions,
    post: &PostRow,
    request: &CommentWriteRequest,
    verdict: CommentVerdict,
) {
    let Some(kind) =
        comment_notification_kind(verdict, options.comments_notify, options.moderation_notify)
    else {
        return;
    };
    let recipient = options.admin_email.trim().to_string();
    if recipient.is_empty() {
        return;
    }
    let home = options.home.trim().trim_end_matches('/');
    let post_url = if home.is_empty() {
        format!("/posts/{}", post.slug)
    } else {
        format!("{}/posts/{}", home, post.slug)
    };
    let mail = match kind {
        NotificationKind::Approved => build_comment_approved_notify(
            &options.title,
            &post.title,
            &request.author,
            &request.content,
            &post_url,
            &recipient,
        ),
        NotificationKind::Moderation => build_comment_moderation_notify(
            &options.title,
            &post.title,
            &request.author,
            &request.content,
            &post_url,
            &recipient,
        ),
    };
    if let Err(err) = state.mailer.send(&mail).await {
        tracing::warn!(error = %err, "评论通知邮件发送失败");
    }
}

/// 评论通过后的作者通知（G-14，对齐 WP `wp_notify_postauthor()`）。
///
/// 收件人取文章作者与父评论作者（去空、去重、跳过评论者本人），文章链接沿用站内
/// `/posts/{slug}` 形态；任一查询失败都静默返回——通知失败不影响审核结果。
async fn notify_comment_authors(state: &AppState, comment_id: i64) {
    let Ok(options) = state.repo.site_options().await else {
        return;
    };
    let Ok(Some(comment)) = state.repo.comment_admin_by_id(comment_id).await else {
        return;
    };
    let Ok(targets) = state
        .repo
        .comment_notify_targets(comment.post_id, comment_id)
        .await
    else {
        return;
    };
    let Ok(Some(post)) = state.repo.get_post_by_id(comment.post_id).await else {
        return;
    };
    let home = options.home.trim().trim_end_matches('/');
    let post_url = if home.is_empty() {
        format!("/posts/{}", post.slug)
    } else {
        format!("{}/posts/{}", home, post.slug)
    };
    for (recipient, is_reply) in comment_author_recipients(&targets) {
        let mail = build_comment_author_notify(
            &options.title,
            &post.title,
            &comment.author,
            &comment.content,
            &post_url,
            &recipient,
            is_reply,
        );
        if let Err(err) = state.mailer.send(&mail).await {
            tracing::warn!(error = %err, "评论作者通知邮件发送失败");
        }
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct ListQuery {
    /// 兼容旧形态的 `?page=N`；前台归档已改为 `/page/N/` 路径，收到它即 301。
    page: Option<i64>,
    /// WP 的规范分页查询变量；与 `page` 同时出现时以它为准。
    paged: Option<i64>,
    #[serde(rename = "s")]
    search: Option<String>,
}

/// 单段 slug 页面（`/{slug}/`）的查询参数：列表参数 + 口令失败标记。
///
/// 该路由既可能是页面 / 文章详情，也可能落到文章列表，所以列表参数照旧解析；
/// 受保护文章走 `/{slug}/` 形态时，「密码不正确」提示需要从同一份查询参数里取（G-20）。
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct PageListQuery {
    #[serde(flatten)]
    list: ListQuery,
    postpass: Option<String>,
}

impl ListQuery {
    /// 生效页码：`paged` 优先，其次兼容 `page`，非法值回落到 1。
    fn resolved_page(&self) -> i64 {
        self.paged.or(self.page).unwrap_or(1).max(1)
    }

    /// 请求是否带页码查询参数——用于把 `?page=N` / `?paged=N` 301 到 `page/N/` 路径。
    fn has_page_query(&self) -> bool {
        self.paged.is_some() || self.page.is_some()
    }
}

/// 评论提交后回跳携带的待审提示查询参数。
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct CommentNoticeQuery {
    comment: Option<String>,
    comment_page: Option<i64>,
    replyto: Option<i64>,
    /// 口令提交失败标记（G-20）：`/postpass` 失败回跳时带 `postpass=fail`。
    postpass: Option<String>,
}

impl CommentNoticeQuery {
    fn is_awaiting(&self) -> bool {
        self.comment.as_deref() == Some("awaiting")
    }

    /// 口令提交失败标记（G-20）：`/postpass` 不通过时把请求带回文章页并附 `postpass=fail`。
    fn postpass_failed(&self) -> bool {
        self.postpass.as_deref() == Some("fail")
    }
}

/// 该页面是否为配置的「博客文章页」（`show_on_front=page` 且命中 `page_for_posts`）。
fn is_posts_page(options: &SiteOptions, page_id: i64) -> bool {
    options.show_on_front == "page"
        && options.page_for_posts > 0
        && page_id == options.page_for_posts
}

async fn build_page(state: &AppState, slug: &str) -> RepoResult<Option<PostRow>> {
    let page = state.repo.get_page_by_slug(slug).await?;
    Ok(page)
}

fn render_page(page: &PostRow) -> String {
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>{title}</title><body><h1>{title}</h1><div class="content">{content}</div><p><a href="/">返回文章列表</a></p></body></html>"#,
        title = html_escape(&page.title),
        content = page.content
    )
}

async fn build_author_list(
    state: &AppState,
    nicename: &str,
    query: ListQuery,
) -> RepoResult<Option<serde_json::Value>> {
    let options = state.repo.site_options().await?;
    let Some(author) = state.repo.author_by_nicename(nicename).await? else {
        return Ok(None);
    };
    let per_page = options.posts_per_page.max(1);
    let page = query.resolved_page();
    let offset = (page - 1) * per_page;
    let total = state.repo.count_posts_by_author(author.id).await?;
    let posts = state
        .repo
        .list_posts_by_author(author.id, per_page, offset)
        .await?;
    let total_pages = (total + per_page - 1) / per_page.max(1);
    let mut items = Vec::with_capacity(posts.len());

    let post_ids: Vec<i64> = posts.iter().map(|p| p.id).collect();
    let terms_map = state.repo.terms_for_posts(&post_ids).await?;
    let thumbs = state.repo.thumbnails_for_posts(&post_ids).await?;
    // 文章格式（G-21）：一次批量取回，保证列表项带 `format` 且不多打 N 次查询。
    let formats = state.repo.post_formats(&post_ids).await?;

    for post in posts {
        let terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        let thumbnail = thumbs.get(&post.id).cloned().unwrap_or(None);
        items.push(serde_json::to_value(to_list_item(
            &options,
            &post,
            author.display_name.clone(),
            &author.nicename,
            terms,
            post_format_of(&formats, post.id),
            thumbnail,
        ))?);
    }

    Ok(Some(serde_json::json!({
        "author": { "id": author.id, "display_name": author.display_name },
        "count": items.len(),
        "total": total,
        "page": page,
        "per_page": per_page,
        "total_pages": total_pages,
        "base_path": format!("/author/{}", nicename),
        "date_format": options.date_format,
        "time_format": options.time_format,
        "posts": items
    })))
}

async fn build_term_list(
    state: &AppState,
    taxonomy: &str,
    slug: &str,
    query: ListQuery,
) -> RepoResult<Option<serde_json::Value>> {
    let options = state.repo.site_options().await?;
    let Some(term) = state.repo.term_by_slug(taxonomy, slug).await? else {
        return Ok(None);
    };
    let per_page = options.posts_per_page.max(1);
    let page = query.resolved_page();
    let offset = (page - 1) * per_page;
    let total = state.repo.count_posts_by_term(term.id).await?;
    let posts = state
        .repo
        .list_posts_by_term(term.id, per_page, offset)
        .await?;
    let total_pages = (total + per_page - 1) / per_page.max(1);
    let mut items = Vec::with_capacity(posts.len());

    let post_ids: Vec<i64> = posts.iter().map(|p| p.id).collect();
    let author_ids: Vec<i64> = posts.iter().map(|p| p.author_id).collect();
    let authors = state.repo.authors_by_ids(&author_ids).await?;
    let terms_map = state.repo.terms_for_posts(&post_ids).await?;
    let thumbs = state.repo.thumbnails_for_posts(&post_ids).await?;
    // 文章格式（G-21）：一次批量取回，保证列表项带 `format` 且不多打 N 次查询。
    let formats = state.repo.post_formats(&post_ids).await?;

    for post in posts {
        let author = authors.get(&post.author_id).cloned().unwrap_or(Author {
            id: post.author_id,
            display_name: "未命名作者".to_string(),
            nicename: String::new(),
        });
        let terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        let thumbnail = thumbs.get(&post.id).cloned().unwrap_or(None);
        items.push(serde_json::to_value(to_list_item(
            &options,
            &post,
            author.display_name,
            &author.nicename,
            terms,
            post_format_of(&formats, post.id),
            thumbnail,
        ))?);
    }

    let base = match taxonomy {
        "category" => &options.category_base,
        "post_tag" => &options.tag_base,
        _ => "term",
    };

    Ok(Some(serde_json::json!({
        "term": serde_json::to_value(&term)?,
        "count": items.len(),
        "total": total,
        "page": page,
        "per_page": per_page,
        "total_pages": total_pages,
        "base_path": format!("/{}/{}", base, slug),
        "date_format": options.date_format,
        "time_format": options.time_format,
        "posts": items
    })))
}

/// 日期归档列表（`/2027/`、`/2027/01/`、`/2027/01/02/`）。
///
/// 区间按 `post_date`（站点本地时间）闭区间取已发布文章；区间内没有文章时返回 `None`，
/// 由调用方给 404——与 WP 的日期归档行为一致（空日期归档不渲染空页）。
async fn build_date_archive(
    state: &AppState,
    archive: &util::DateArchive,
    query: ListQuery,
) -> RepoResult<Option<serde_json::Value>> {
    let options = state.repo.site_options().await?;
    let per_page = options.posts_per_page.max(1);
    let page = query.resolved_page();
    let offset = (page - 1) * per_page;
    let (from, to) = archive.bounds();
    let total = state.repo.count_posts_by_date_range(&from, &to).await?;
    if total <= 0 {
        return Ok(None);
    }
    let posts = state
        .repo
        .list_posts_by_date_range(&from, &to, per_page, offset)
        .await?;
    let total_pages = (total + per_page - 1) / per_page.max(1);
    let mut items = Vec::with_capacity(posts.len());

    let post_ids: Vec<i64> = posts.iter().map(|p| p.id).collect();
    let author_ids: Vec<i64> = posts.iter().map(|p| p.author_id).collect();
    let authors = state.repo.authors_by_ids(&author_ids).await?;
    let terms_map = state.repo.terms_for_posts(&post_ids).await?;
    let thumbs = state.repo.thumbnails_for_posts(&post_ids).await?;
    // 文章格式（G-21）：一次批量取回，保证列表项带 `format` 且不多打 N 次查询。
    let formats = state.repo.post_formats(&post_ids).await?;

    for post in posts {
        let author = authors.get(&post.author_id).cloned().unwrap_or(Author {
            id: post.author_id,
            display_name: "未命名作者".to_string(),
            nicename: String::new(),
        });
        let terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        let thumbnail = thumbs.get(&post.id).cloned().unwrap_or(None);
        items.push(serde_json::to_value(to_list_item(
            &options,
            &post,
            author.display_name,
            &author.nicename,
            terms,
            post_format_of(&formats, post.id),
            thumbnail,
        ))?);
    }

    Ok(Some(serde_json::json!({
        // 复用术语归档的渲染口径：`term` 承载标题与副标题。
        "term": { "name": archive.title(), "description": "按日期归档的已发布文章。" },
        "archive": { "year": archive.year, "month": archive.month, "day": archive.day },
        "count": items.len(),
        "total": total,
        "page": page,
        "per_page": per_page,
        "total_pages": total_pages,
        // 分页链接按零填充的规范路径生成，避免 `/2027/1/page/2/` 这类非规范地址外泄。
        "base_path": archive.canonical_path(),
        "date_format": options.date_format,
        "time_format": options.time_format,
        "posts": items
    })))
}

/// 路由侧的日期归档兜底：只在固定链接结构「形态不匹配」时调用。
///
/// 结构为空（Plain）时不启用——Plain 模式下 `/2027/01/` 不是 WP 的归档入口。
/// 段数口径：`/%postname%/` 这类一段结构下，`/2027/` 会被当成 slug（404，与 WP 一致），
/// 因此这里只接 2 段（年+月）与 3 段（年+月+日）；1 段不启用日期归档。
async fn date_archive_fallback(
    state: &AppState,
    options: &SiteOptions,
    segments: &[&str],
    query: ListQuery,
) -> Option<Response> {
    if options.permalink_structure.trim().is_empty() || !(2..=3).contains(&segments.len()) {
        return None;
    }
    let archive = util::date_archive_from_segments(segments)?;
    // 301 规范化（G-16）：`/2027/1` 与 `/2027/01` 语义相同，统一跳零填充形态，
    // 避免同一归档被搜索引擎当成两个页面；已是规范形态时不跳，保持零额外往返。
    // 分页后缀一并带过去，否则 `/2027/1/page/2/` 会被跳回第 1 页。
    let page = query.resolved_page();
    let mut requested = format!("/{}", segments.join("/"));
    let mut canonical = archive.canonical_path();
    if page > 1 {
        requested.push_str(&format!("/page/{page}"));
        canonical.push_str(&format!("/page/{page}"));
    }
    if requested != canonical {
        // 用 301（永久移动）而不是 `Redirect::permanent` 的 308：归档只是地址规范化，
        // 与 WP `redirect_canonical` 的 301 口径一致。
        let mut response = StatusCode::MOVED_PERMANENTLY.into_response();
        if let Ok(value) = HeaderValue::from_str(&canonical) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        return Some(response);
    }
    match build_date_archive(state, &archive, query).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(state).await;
            Some(term_list_response(&payload, offset_minutes))
        }
        Ok(None) => None,
        Err(err) => Some(repo_error_response(err)),
    }
}

async fn build_list(state: &AppState, query: ListQuery) -> RepoResult<serde_json::Value> {
    let options = state.repo.site_options().await?;
    let per_page = options.posts_per_page.max(1);
    let page = query.resolved_page();
    let offset = (page - 1) * per_page;
    let keyword = query.search.clone().unwrap_or_default();
    let (total, posts) = if keyword.trim().is_empty() {
        let total = state.repo.count_published_posts().await?;
        let posts = state.repo.list_posts(per_page, offset).await?;
        (total, posts)
    } else {
        let total = state.repo.count_search_posts(&keyword).await?;
        let posts = state.repo.search_posts(&keyword, per_page, offset).await?;
        (total, posts)
    };
    let total_pages = (total + per_page - 1) / per_page.max(1);
    let mut items = Vec::with_capacity(posts.len());

    let post_ids: Vec<i64> = posts.iter().map(|p| p.id).collect();
    let author_ids: Vec<i64> = posts.iter().map(|p| p.author_id).collect();
    let authors = state.repo.authors_by_ids(&author_ids).await?;
    let terms_map = state.repo.terms_for_posts(&post_ids).await?;
    let thumbs = state.repo.thumbnails_for_posts(&post_ids).await?;
    // 文章格式（G-21）：一次批量取回，保证列表项带 `format` 且不多打 N 次查询。
    let formats = state.repo.post_formats(&post_ids).await?;
    // 受保护文章（G-20）：一次批量问出哪些文章设了口令，列表 / feed 只把摘要换成提示；
    // 正文本来就不进列表装配，这里再掐掉摘要，受保护内容不会从列表渗出。
    let protected_ids: std::collections::HashSet<i64> = state
        .repo
        .protected_post_ids(&post_ids)
        .await?
        .into_iter()
        .collect();

    for post in posts {
        let author = authors.get(&post.author_id).cloned().unwrap_or(Author {
            id: post.author_id,
            display_name: "未命名作者".to_string(),
            nicename: String::new(),
        });
        let terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        let thumbnail = thumbs.get(&post.id).cloned().unwrap_or(None);
        let mut item = to_list_item(
            &options,
            &post,
            author.display_name,
            &author.nicename,
            terms,
            post_format_of(&formats, post.id),
            thumbnail,
        );
        if protected_ids.contains(&post.id) {
            item.excerpt = PROTECTED_EXCERPT.to_string();
            item.password_required = true;
        }
        items.push(serde_json::to_value(item)?);
    }

    Ok(serde_json::json!({
        "site": serde_json::to_value(&options)?,
        "count": items.len(),
        "total": total,
        "page": page,
        "per_page": per_page,
        "total_pages": total_pages,
        "search": keyword,
        "posts": items
    }))
}

async fn build_detail(
    state: &AppState,
    slug: &str,
    comment_page: i64,
) -> RepoResult<(SiteOptions, Option<PostDetail>)> {
    let options = state.repo.site_options().await?;
    let Some(post) = state.repo.get_post_by_slug(slug).await? else {
        return Ok((options, None));
    };
    let detail = build_detail_row(state, &options, post, comment_page).await?;
    Ok((options, Some(detail)))
}

/// 按 ID 取文章详情，供含 `%post_id%` 的固定链接结构；只有已发布的文章可见。
async fn build_detail_by_id(
    state: &AppState,
    post_id: i64,
    comment_page: i64,
) -> RepoResult<(SiteOptions, Option<PostDetail>)> {
    let options = state.repo.site_options().await?;
    let Some(post) = state.repo.get_post_by_id(post_id).await? else {
        return Ok((options, None));
    };
    if post.post_type != "post" || post.status != "publish" {
        return Ok((options, None));
    }
    let detail = build_detail_row(state, &options, post, comment_page).await?;
    Ok((options, Some(detail)))
}

/// 私密文章详情：口径对齐 WP `read_private_posts`——作者本人可读自己的私密文章，
/// 编辑及以上（`ReadPrivatePosts`）可读全部；其余访问者一律当作文章不存在（404 不泄露存在性）。
async fn build_private_detail(
    state: &AppState,
    slug: &str,
    comment_page: i64,
    viewer: Option<&models::AdminUser>,
) -> RepoResult<(SiteOptions, Option<PostDetail>)> {
    let options = state.repo.site_options().await?;
    let Some(viewer) = viewer else {
        return Ok((options, None));
    };
    let Some(post) = state.repo.get_private_post_by_slug(slug).await? else {
        return Ok((options, None));
    };
    let visible = viewer.id == post.author_id
        || viewer
            .capabilities
            .has(models::Capability::ReadPrivatePosts);
    if !visible {
        return Ok((options, None));
    }
    let detail = build_detail_row(state, &options, post, comment_page).await?;
    Ok((options, Some(detail)))
}

/// 把一篇文章装配成详情载荷（正文、作者、术语、分页评论、特色封面）。
async fn build_detail_row(
    state: &AppState,
    options: &SiteOptions,
    post: PostRow,
    comment_page: i64,
) -> RepoResult<PostDetail> {
    let author = state.repo.author(post.author_id).await?;
    let terms = state.repo.terms_for_post(post.id).await?;
    let comment_total = state.repo.count_public_comments(post.id).await?;
    let per_page = options.comments_per_page.max(1);
    let comment_total_pages = ((comment_total + per_page - 1) / per_page).max(1);
    let comment_page = comment_page.max(1).min(comment_total_pages.max(1));
    let offset = (comment_page - 1) * per_page;
    let comments = state
        .repo
        .comments_for_post(post.id, &options.comment_order, per_page, offset)
        .await?;
    let thumbnail = state.repo.thumbnail_for_post(post.id).await?;
    // 封面 `srcset`（G-18）：读封面附件的 `_wp_attachment_metadata`，按真实派生档宽度生成。
    let (thumbnail_srcset, thumbnail_sizes) = match &thumbnail {
        Some(item) => match state.repo.attachment_record_by_id(item.id).await {
            Ok(Some(record)) => match media::attachment_metadata_from_json(&record.metadata) {
                Some(metadata) => match media::srcset_from_metadata(&metadata) {
                    Some(srcset) => (Some(srcset), Some(media::sizes_attr(&metadata))),
                    None => (None, None),
                },
                None => (None, None),
            },
            _ => (None, None),
        },
        None => (None, None),
    };
    Ok(to_detail(
        options,
        &post,
        author.display_name,
        &author.nicename,
        terms,
        state
            .repo
            .post_format(post.id)
            .await?
            .unwrap_or_else(|| post_format::STANDARD.to_string()),
        comments,
        comment_page,
        comment_total_pages,
        thumbnail,
        thumbnail_srcset,
        thumbnail_sizes,
    ))
}

/// 列表装配时的格式取值：命中批量结果用该 slug，否则按 WP `get_post_class()` 的 `format-standard`。
fn post_format_of(formats: &HashMap<i64, String>, post_id: i64) -> String {
    formats
        .get(&post_id)
        .cloned()
        .unwrap_or_else(|| post_format::STANDARD.to_string())
}

fn to_list_item(
    options: &SiteOptions,
    post: &PostRow,
    author: String,
    author_nicename: &str,
    terms: Vec<TermSummary>,
    format: String,
    thumbnail: Option<models::AttachmentSummary>,
) -> PostListItem {
    // 对齐 WP REST：`date` / `modified` 给站点本地时间，`*_gmt` 给库内 UTC 原值。
    let offset_minutes = site_time::offset_minutes(options.gmt_offset);
    let url = post_url(options, post, &terms, author_nicename);
    PostListItem {
        id: post.id,
        title: post.title.clone(),
        excerpt: util::excerpt_text(&post.excerpt, &post.content, util::EXCERPT_MAX_CHARS),
        author,
        date: date_fmt::to_local(&post.date, offset_minutes),
        date_gmt: post.date.clone(),
        slug: post.slug.clone(),
        comment_count: post.comment_count,
        modified: date_fmt::to_local(&post.modified, offset_minutes),
        modified_gmt: post.modified.clone(),
        url,
        terms,
        thumbnail,
        password_required: false,
        format,
    }
}

#[allow(clippy::too_many_arguments)]
fn to_detail(
    options: &SiteOptions,
    post: &PostRow,
    author: String,
    author_nicename: &str,
    terms: Vec<TermSummary>,
    format: String,
    comments: Vec<models::CommentRow>,
    comment_page: i64,
    comment_total_pages: i64,
    thumbnail: Option<models::AttachmentSummary>,
    thumbnail_srcset: Option<String>,
    thumbnail_sizes: Option<String>,
) -> PostDetail {
    let url = post_url(options, post, &terms, author_nicename);
    PostDetail {
        id: post.id,
        title: post.title.clone(),
        content: post.content.clone(),
        excerpt: post.excerpt.clone(),
        author,
        date: date_fmt::to_local(&post.date, site_time::offset_minutes(options.gmt_offset)),
        date_gmt: post.date.clone(),
        modified: date_fmt::to_local(
            &post.modified,
            site_time::offset_minutes(options.gmt_offset),
        ),
        modified_gmt: post.modified.clone(),
        slug: post.slug.clone(),
        comment_status: post.comment_status.clone(),
        terms,
        comments,
        comment_page,
        comment_total_pages,
        thumbnail,
        thumbnail_srcset,
        thumbnail_sizes,
        url,
        password_required: false,
        format,
    }
}

async fn api_distribution(State(state): State<AppState>) -> Response {
    match state.repo.post_distribution().await {
        Ok(rows) => Json(serde_json::json!({
            "posts": rows.into_iter().map(|(bucket, total)| serde_json::json!({ "bucket": bucket, "total": total })).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(err) => repo_error_response(err),
    }
}

async fn api_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<ListQuery>,
) -> Response {
    match build_page(&state, &slug).await {
        Ok(Some(page)) => {
            let options = match state.repo.site_options().await {
                Ok(options) => options,
                Err(err) => return repo_error_response(err),
            };
            if is_posts_page(&options, page.id) {
                return api_post_list(State(state), Query(query)).await;
            }
            Json(page).into_response()
        }
        Ok(None) => not_found_json("未找到页面"),
        Err(err) => repo_error_response(err),
    }
}

async fn page_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<PageListQuery>,
    headers: HeaderMap,
) -> Response {
    match build_page(&state, &slug).await {
        Ok(Some(page)) => {
            let options = match state.repo.site_options().await {
                Ok(options) => options,
                Err(err) => return repo_error_response(err),
            };
            if is_posts_page(&options, page.id) {
                return article_list_page(State(state), Query(query.list)).await;
            }
            Html(render_page(&page)).into_response()
        }
        Ok(None) => {
            // 单段路径先按页面解析，未命中再回落文章（对齐 WP `is_single`）；
            // 回落仅在固定链接结构本身就接受单段 slug 时生效，保持「结构优先」口径。
            let options = match state.repo.site_options().await {
                Ok(options) => options,
                Err(err) => return repo_error_response(err),
            };
            if util::permalink_slug_from_segments(&options.permalink_structure, &[slug.as_str()])
                .is_none()
            {
                return not_found_html("未找到页面");
            }
            let viewer = state.auth.session_user(&headers);
            match build_detail_visible(&state, &slug, 1, viewer.as_ref()).await {
                Ok((options, Some(detail))) => {
                    let notice = CommentNoticeQuery {
                        postpass: query.postpass.clone(),
                        ..CommentNoticeQuery::default()
                    };
                    match render_detail_page(&state, &options, &detail, &notice, &headers).await {
                        Ok(response) => response,
                        Err(err) => repo_error_response(err),
                    }
                }
                Ok((_, None)) => not_found_html("未找到页面"),
                Err(err) => repo_error_response(err),
            }
        }
        Err(err) => repo_error_response(err),
    }
}

async fn api_author(
    State(state): State<AppState>,
    Path(nicename): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    match build_author_list(&state, &nicename, page).await {
        Ok(Some(payload)) => Json(payload).into_response(),
        Ok(None) => not_found_json("未找到作者"),
        Err(err) => repo_error_response(err),
    }
}

async fn author_page(
    State(state): State<AppState>,
    Path(nicename): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    if let Some(response) = paged_query_redirect(&format!("/author/{nicename}"), &page) {
        return response;
    }
    match build_author_list(&state, &nicename, page).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(&state).await;
            term_list_response(&payload, offset_minutes)
        }
        Ok(None) => not_found_html("未找到作者"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_category(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    match build_term_list(&state, "category", &slug, page).await {
        Ok(Some(payload)) => Json(payload).into_response(),
        Ok(None) => not_found_json("未找到分类"),
        Err(err) => repo_error_response(err),
    }
}

async fn api_tag(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    match build_term_list(&state, "post_tag", &slug, page).await {
        Ok(Some(payload)) => Json(payload).into_response(),
        Ok(None) => not_found_json("未找到标签"),
        Err(err) => repo_error_response(err),
    }
}

async fn category_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    let base_path = match state.repo.site_options().await {
        Ok(options) => format!("/{}/{}", options.category_base, slug),
        Err(err) => return repo_error_response(err),
    };
    if let Some(response) = paged_query_redirect(&base_path, &page) {
        return response;
    }
    match build_term_list(&state, "category", &slug, page).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(&state).await;
            term_list_response(&payload, offset_minutes)
        }
        Ok(None) => not_found_html("未找到分类"),
        Err(err) => repo_error_response(err),
    }
}

async fn tag_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(page): Query<ListQuery>,
) -> Response {
    let base_path = match state.repo.site_options().await {
        Ok(options) => format!("/{}/{}", options.tag_base, slug),
        Err(err) => return repo_error_response(err),
    };
    if let Some(response) = paged_query_redirect(&base_path, &page) {
        return response;
    }
    match build_term_list(&state, "post_tag", &slug, page).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(&state).await;
            term_list_response(&payload, offset_minutes)
        }
        Ok(None) => not_found_html("未找到标签"),
        Err(err) => repo_error_response(err),
    }
}

/// 两段路径的兜底入口：先按固定链接结构解析成文章，命中即渲染文章详情；解析不出或文章
/// 不存在时再按配置的 `category_base` / `tag_base` 分发归档，最后才 404。
///
/// 这样 `/%category%/%postname%/`、`/%author%/%postname%/`、`/%year%/%postname%/` 等两段结构
/// 真正可用。已知差异（见 docs/03 P-08）：文章优先于归档，即 `/category/{slug}` 请求在结构为
/// `/%category%/%postname%/` 且存在同 slug 文章时渲染文章而非归档，WP 由 rewrite 规则顺序决定，
/// 这里等价于「文章规则优先」。
async fn term_archive_by_base(
    State(state): State<AppState>,
    Path((base, slug)): Path<(String, String)>,
    Query(page): Query<ListQuery>,
    headers: HeaderMap,
) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let viewer = state.auth.session_user(&headers);
    if let Some(post_id) = util::permalink_post_id_from_segments(
        &options.permalink_structure,
        &[base.as_str(), slug.as_str()],
    ) {
        match build_detail_by_id(&state, post_id, 1).await {
            Ok((detail_options, Some(detail))) => {
                let offset_minutes = site_offset_minutes(&state).await;
                return Html(render_detail(
                    &detail_options,
                    &detail,
                    false,
                    None,
                    offset_minutes,
                ))
                .into_response();
            }
            Ok((_, None)) => {}
            Err(err) => return repo_error_response(err),
        }
    }
    if let Some(article_slug) = util::permalink_slug_from_segments(
        &options.permalink_structure,
        &[base.as_str(), slug.as_str()],
    ) {
        match build_detail_visible(&state, &article_slug, 1, viewer.as_ref()).await {
            Ok((detail_options, Some(detail))) => {
                let offset_minutes = site_offset_minutes(&state).await;
                return Html(render_detail(
                    &detail_options,
                    &detail,
                    false,
                    None,
                    offset_minutes,
                ))
                .into_response();
            }
            Ok((_, None)) => {}
            Err(err) => return repo_error_response(err),
        }
    } else {
        // 结构形态不匹配时才走日期归档兜底（Q15「结构优先」）；查询串分页也在这里
        // 301 到 WP 的路径形态，日期段先取零填充形态，避免二次跳转。
        let redirect_base = match util::date_archive_from_segments(&[base.as_str(), slug.as_str()])
        {
            Some(archive) => archive.canonical_path(),
            None => format!("/{base}/{slug}"),
        };
        if let Some(response) = paged_query_redirect(&redirect_base, &page) {
            return response;
        }
        if let Some(response) = date_archive_fallback(
            &state,
            &options,
            &[base.as_str(), slug.as_str()],
            page.clone(),
        )
        .await
        {
            return response;
        }
    }
    let taxonomy = if base == options.category_base {
        "category"
    } else if base == options.tag_base {
        "post_tag"
    } else {
        return not_found_html("未找到分类或标签");
    };
    match build_term_list(&state, taxonomy, &slug, page).await {
        Ok(Some(payload)) => {
            let offset_minutes = site_offset_minutes(&state).await;
            term_list_response(&payload, offset_minutes)
        }
        Ok(None) => not_found_html("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

/// 三段固定链接（如 `/%year%/%monthnum%/%postname%/`）：命中即渲染文章详情，否则 404。
async fn permalink_post_page_3(
    State(state): State<AppState>,
    Path((a, b, c)): Path<(String, String, String)>,
    Query(notice): Query<CommentNoticeQuery>,
    headers: HeaderMap,
) -> Response {
    permalink_post_page_inner(state, &[a, b, c], notice, headers).await
}

/// 四段固定链接（如 `/%year%/%monthnum%/%day%/%postname%/`）。
async fn permalink_post_page_4(
    State(state): State<AppState>,
    Path((a, b, c, d)): Path<(String, String, String, String)>,
    Query(notice): Query<CommentNoticeQuery>,
    headers: HeaderMap,
) -> Response {
    permalink_post_page_inner(state, &[a, b, c, d], notice, headers).await
}

/// 五段固定链接（如 `/%year%/%monthnum%/%day%/%category%/%postname%/`）。
async fn permalink_post_page_5(
    State(state): State<AppState>,
    Path((a, b, c, d, e)): Path<(String, String, String, String, String)>,
    Query(notice): Query<CommentNoticeQuery>,
    headers: HeaderMap,
) -> Response {
    // 日归档分页：`/2027/01/02/page/2/`。`page` 在 WP 里是 rewrite 保留段，分页规则
    // 先于文章解析命中，这里同样优先，避免日归档翻页链接落到 404。
    if d == "page"
        && let Ok(n) = e.parse::<i64>()
    {
        return render_archive_page(
            &state,
            &[a.as_str(), b.as_str(), c.as_str()],
            n,
            ListQuery::default(),
        )
        .await;
    }
    permalink_post_page_inner(state, &[a, b, c, d, e], notice, headers).await
}

async fn permalink_post_page_inner(
    state: AppState,
    segments: &[String],
    notice: CommentNoticeQuery,
    headers: HeaderMap,
) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    let viewer = state.auth.session_user(&headers);
    let comment_page = notice.comment_page.unwrap_or(1);
    if let Some(post_id) =
        util::permalink_post_id_from_segments(&options.permalink_structure, &refs)
    {
        return match build_detail_by_id(&state, post_id, comment_page).await {
            Ok((detail_options, Some(detail))) => {
                match render_detail_page(&state, &detail_options, &detail, &notice, &headers).await
                {
                    Ok(response) => response,
                    Err(err) => repo_error_response(err),
                }
            }
            Ok((_, None)) => not_found_html("未找到文章"),
            Err(err) => repo_error_response(err),
        };
    }
    match util::permalink_slug_from_segments(&options.permalink_structure, &refs) {
        Some(slug) => {
            match build_detail_visible(&state, &slug, comment_page, viewer.as_ref()).await {
                Ok((detail_options, Some(detail))) => {
                    match render_detail_page(&state, &detail_options, &detail, &notice, &headers)
                        .await
                    {
                        Ok(response) => response,
                        Err(err) => repo_error_response(err),
                    }
                }
                Ok((_, None)) => not_found_html("未找到文章"),
                Err(err) => repo_error_response(err),
            }
        }
        None => match date_archive_fallback(&state, &options, &refs, ListQuery::default()).await {
            Some(response) => response,
            None => not_found_html("未找到文章"),
        },
    }
}

/// 按配置基数解析的归档 JSON 入口。
async fn api_term_by_base(
    State(state): State<AppState>,
    Path((base, slug)): Path<(String, String)>,
    Query(page): Query<ListQuery>,
) -> Response {
    let options = match state.repo.site_options().await {
        Ok(options) => options,
        Err(err) => return repo_error_response(err),
    };
    let taxonomy = if base == options.category_base {
        "category"
    } else if base == options.tag_base {
        "post_tag"
    } else {
        return not_found_json("未找到分类或标签");
    };
    match build_term_list(&state, taxonomy, &slug, page).await {
        Ok(Some(payload)) => Json(payload).into_response(),
        Ok(None) => not_found_json("未找到分类或标签"),
        Err(err) => repo_error_response(err),
    }
}

fn post_url(
    options: &SiteOptions,
    post: &PostRow,
    terms: &[models::TermSummary],
    author_nicename: &str,
) -> String {
    // 固定链接里的 %year%/%monthnum%/%day% 取站点本地日期：文章按本地日期归档，
    // 与页面展示、WP 用 post_date（本地）展开链接的口径一致。
    let local_date = date_fmt::to_local(&post.date, site_time::offset_minutes(options.gmt_offset));
    util::build_post_permalink(
        &options.permalink_structure,
        &options.home,
        post.id,
        &post.slug,
        &local_date,
        primary_category_slug(terms),
        author_nicename,
        primary_tag_slug(terms),
    )
}

/// 固定链接 `%tag%` 段的取值：按 `terms_for_post` 的排序取第一个标签项（近似 WP
/// `get_the_tags()[0]`）；无标签时返回空串，由 `build_post_permalink` 回退 `tag`。
fn primary_tag_slug(terms: &[models::TermSummary]) -> &str {
    terms
        .iter()
        .find(|term| term.taxonomy == "post_tag")
        .map(|term| term.slug.as_str())
        .unwrap_or("")
}

/// 固定链接 `%category%` 段的取值：按 `terms_for_post` 的排序取第一个分类项，
/// 近似 WP `get_the_category()[0]`（WP 默认按名称排序）；无分类时返回空串，由
/// `build_post_permalink` 回退默认分类 slug。
fn primary_category_slug(terms: &[models::TermSummary]) -> &str {
    terms
        .iter()
        .find(|term| term.taxonomy == "category")
        .map(|term| term.slug.as_str())
        .unwrap_or("")
}

fn term_url(options: &SiteOptions, taxonomy: &str, slug: &str) -> String {
    let home = options.home.trim_end_matches('/');
    let base = match taxonomy {
        "category" => &options.category_base,
        "post_tag" => &options.tag_base,
        _ => return format!("{home}/term/{slug}/"),
    };
    // 术语归档与文章一致按 WP 形态带尾斜杠。
    format!("{home}/{base}/{slug}/")
}

fn render_term_list(payload: &serde_json::Value, offset_minutes: i32) -> String {
    let term = payload
        .get("term")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let name = term
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let description = term
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let date_format = payload
        .get("date_format")
        .and_then(|v| v.as_str())
        .unwrap_or("Y-m-d");
    let time_format = payload
        .get("time_format")
        .and_then(|v| v.as_str())
        .unwrap_or("H:i");
    let posts = payload
        .get("posts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let page = payload["page"].as_i64().unwrap_or(1);
    let total_pages = payload["total_pages"].as_i64().unwrap_or(1);
    let base_path = payload["base_path"].as_str().unwrap_or("/");
    let pagination = util::render_archive_pagination(page, total_pages, "", base_path, "s");

    let mut rows = String::new();
    for post in posts {
        let title = post["title"].as_str().unwrap_or_default();
        let excerpt = post["excerpt"].as_str().unwrap_or_default();
        let author = post["author"].as_str().unwrap_or_default();
        // payload 的 date 已是站点本地时间；页面统一从 date_gmt（UTC）换算，避免二次偏移。
        let date = post["date_gmt"].as_str().unwrap_or_default();
        let formatted_date =
            date_fmt::format_datetime(date, offset_minutes, date_format, time_format);
        let url = post["url"].as_str().unwrap_or_default();
        rows.push_str(&format!(
            r#"<article class="post"><h2><a href="{}">{}</a></h2><p class="meta">{} · {}</p><p>{}</p></article>"#,
            html_escape(url),
            html_escape(title),
            html_escape(author),
            html_escape(&formatted_date),
            html_escape(excerpt)
        ));
    }

    if rows.is_empty() {
        rows = "<p>没有匹配文章。</p>".to_string();
    }

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>{title}</title><body><h1>{title}</h1><p>{description}</p><main>{rows}</main>{pagination}<p><a href="/">返回文章列表</a></p></body></html>"#,
        title = html_escape(name),
        description = html_escape(description),
        rows = rows,
        pagination = pagination
    )
}

fn render_detail(
    options: &SiteOptions,
    detail: &PostDetail,
    pending_notice: bool,
    replyto: Option<i64>,
    offset_minutes: i32,
) -> String {
    // PostDetail 的 date / modified 已是站点本地时间；页面统一从 *_gmt 换算，避免二次偏移。
    let formatted_date = date_fmt::format_datetime(
        &detail.date_gmt,
        offset_minutes,
        &options.date_format,
        &options.time_format,
    );
    let formatted_modified = date_fmt::format_datetime(
        &detail.modified_gmt,
        offset_minutes,
        &options.date_format,
        &options.time_format,
    );
    let thumbnail_block = match &detail.thumbnail {
        Some(thumbnail) => {
            // `srcset` / `sizes`（G-18）只在有真实派生档时输出，否则退回单张原图。
            let responsive = match (&detail.thumbnail_srcset, &detail.thumbnail_sizes) {
                (Some(srcset), Some(sizes)) => format!(
                    r#" srcset="{}" sizes="{}""#,
                    html_escape(srcset),
                    html_escape(sizes)
                ),
                _ => String::new(),
            };
            format!(
                r#"<figure class="thumbnail"><img src="/wp-content/uploads/{}" alt="{}"{responsive}><figcaption>{}</figcaption></figure>"#,
                html_escape(&thumbnail.file_path),
                html_escape(&thumbnail.alt),
                html_escape(&thumbnail.title),
            )
        }
        None => String::new(),
    };

    let term_links: Vec<String> = detail
        .terms
        .iter()
        .map(|term| {
            let href = term_url(options, &term.taxonomy, &term.slug);
            format!(
                r#"<a href="{}">{}</a>"#,
                html_escape(&href),
                html_escape(&term.name)
            )
        })
        .collect();

    let comment_total = detail.comments.len();
    let tree = models::build_comment_tree(detail.comments.clone());
    let max_depth = options.thread_comments_depth.max(1);
    let comments: Vec<String> = tree
        .iter()
        .map(|node| render_comment_node(node, options, 1, max_depth, offset_minutes))
        .collect();
    let comment_pagination = comment_front_pagination(
        &detail.url,
        detail.comment_page,
        detail.comment_total_pages,
        pending_notice,
    );

    let parent_field = replyto
        .map(|pid| format!(r#"<input type="hidden" name="comment_parent" value="{pid}">"#))
        .unwrap_or_default();
    let comments_block = if detail.comment_status == "open" {
        let form = format!(
            r#"<form method="post" action="/posts/{slug}/comments" class="comment-form">
  {parent_field}
  <label>姓名 <input name="author" required maxlength="60"></label>
  <label>评论 <textarea name="content" required rows="4"></textarea></label>
  <button type="submit">提交评论</button>
</form>"#,
            slug = html_escape(&detail.slug),
            parent_field = parent_field,
        );
        format!(
            "<h3>评论（{}）</h3><ul>{}</ul>{}{}",
            comment_total,
            comments.join(""),
            comment_pagination,
            form
        )
    } else {
        "<p>评论已关闭。</p>".to_string()
    };

    let notice = if pending_notice {
        r#"<p class="comment-notice">评论已提交，等待站点审核通过后显示。</p>"#
    } else {
        ""
    };

    // 文章格式（G-21）：容器带 `format-{slug}` / `format-standard`（对齐 `get_post_class()`），
    // 非标准格式再在 meta 行尾附中文标签，避免只有 CSS 类没有可读信息。
    let format_class = format!("format-{}", detail.format);
    let format_meta = if detail.format == post_format::STANDARD {
        String::new()
    } else {
        format!(
            " · 格式：{}",
            html_escape(post_format::label(&detail.format))
        )
    };

    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <title>{title}</title>
  <style>
    body {{ max-width: 760px; margin: 40px auto; padding: 0 16px; font-family: system-ui, sans-serif; }}
    .meta {{ color: #666; font-size: 14px; }}
    .terms a {{ margin-right: 8px; }}
    .comment-form {{ margin-top: 20px; }}
    .comment-form label {{ display: block; margin: 10px 0; }}
    .comment-form input, .comment-form textarea {{ width: 100%; }}
    .comment-form button {{ margin-top: 8px; }}
    .comment-notice {{ color: #8a6d00; background: #fff8e6; padding: 8px 12px; border-radius: 6px; }}
  </style>
</head>
<body>
  <article class="post {format_class}">
    {thumbnail_block}
    <h1>{title}</h1>
    <p class="meta">{author} · {date} · 最后更新 {modified}{format_meta}</p>
    <div class="content">{content}</div>
    <p class="terms">分类/标签：{terms}</p>
    {notice}
    {comments_block}
    <p><a href="/">返回文章列表</a></p>
  </article>
</body>
</html>"#,
        title = html_escape(&detail.title),
        author = html_escape(&detail.author),
        date = html_escape(&formatted_date),
        modified = html_escape(&formatted_modified),
        content = detail.content,
        terms = term_links.join(" "),
        notice = notice,
        comments_block = comments_block,
        thumbnail_block = thumbnail_block,
        format_class = format_class,
        format_meta = format_meta
    )
}

fn render_settings_page(options: &SiteOptions, pages: &[PostRow]) -> String {
    let blog_public_checked = if options.blog_public { "checked" } else { "" };
    let comment_status_open = selected(options.default_comment_status == "open");
    let comment_status_closed = selected(options.default_comment_status == "closed");
    let privacy_none_selected = selected(options.page_for_privacy_policy == 0);
    let privacy_page_options: String = pages
        .iter()
        .map(|page| {
            let selected = selected(page.id == options.page_for_privacy_policy);
            format!(
                r#"<option value="{id}" {selected}>{title}（ID {id}）</option>"#,
                id = page.id,
                selected = selected,
                title = html_escape(&page.title)
            )
        })
        .collect();
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>站点设置</title>
<style>body{{max-width:760px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0}}input,select,textarea{{width:100%}}button{{margin-top:16px}}.note{{color:#666}}section{{margin-top:24px;border-top:1px solid #eee;padding-top:12px}}h2{{font-size:16px}}</style>
<body>
<h1>站点设置</h1>
<p class="note">最小设置读写：覆盖一期已读取的 `wp_options` 字段，按常规 / 撰写 / 媒体 / 讨论 / 隐私分组。</p>
<form method="post" action="/admin/api/settings">
  <section><h2>常规</h2>
    <label>站点标题<input name="title" value="{title}"></label>
    <label>标语<input name="tagline" value="{tagline}"></label>
    <label>站点首页 URL<input name="home" value="{home}"></label>
    <label>站点地址 URL<input name="site_url" value="{site_url}"></label>
    <label>管理员邮箱<input name="admin_email" type="email" value="{admin_email}"></label>
    <label><input type="checkbox" name="blog_public" value="1" {blog_public_checked}> 允许搜索引擎收录</label>
  </section>
  <section><h2>撰写</h2>
    <label>新文章默认分类 ID<input name="default_category" type="number" min="0" value="{default_category}"></label>
  </section>
  <section><h2>媒体</h2>
    <label>缩略图宽度（像素）<input name="thumbnail_size_w" type="number" min="0" value="{thumb_w}"></label>
    <label>缩略图高度（像素）<input name="thumbnail_size_h" type="number" min="0" value="{thumb_h}"></label>
    <label>中等尺寸宽度（像素）<input name="medium_size_w" type="number" min="0" value="{med_w}"></label>
    <label>中等尺寸高度（像素）<input name="medium_size_h" type="number" min="0" value="{med_h}"></label>
    <label>大尺寸宽度（像素）<input name="large_size_w" type="number" min="0" value="{lg_w}"></label>
    <label>大尺寸高度（像素）<input name="large_size_h" type="number" min="0" value="{lg_h}"></label>
    <label>允许上传类型（扩展名逗号分隔，留空用默认全集）<input name="allowed_upload_mimes" value="{allowed_mimes}" placeholder="{default_mimes}"></label>
  </section>
  <section><h2>讨论</h2>
    <label>每页评论数<input name="comments_per_page" type="number" min="1" value="{comments_per_page}"></label>
    <label>评论排序<select name="comment_order"><option value="asc" {asc}>升序</option><option value="desc" {desc}>降序</option></select></label>
    <label>新评论默认状态<select name="default_comment_status"><option value="open" {status_open}>允许评论</option><option value="closed" {status_closed}>关闭评论</option></select></label>
    <label>嵌套评论<input type="checkbox" name="thread_comments" value="1" {thread_checked}></label>
    <label>嵌套评论深度<input name="thread_comments_depth" type="number" min="1" max="10" value="{thread_depth}"></label>
    <label>评论先入待审<input type="checkbox" name="comment_moderation" value="1" {moderation_checked}></label>
    <label>曾批准作者豁免<input type="checkbox" name="comment_previously_approved" value="1" {previously_checked}></label>
    <label>审核黑名单关键词（换行 / 空白分隔）<textarea name="moderation_keys" rows="3">{moderation_keys}</textarea></label>
    <label>单条评论最多外链数（0 不限制）<input name="comment_max_links" type="number" min="0" value="{max_links}"></label>
    <label>不允许评论关键词（换行 / 空白分隔，命中标记为垃圾）<textarea name="disallowed_keys" rows="3">{disallowed_keys}</textarea></label>
    <label><input type="checkbox" name="comments_notify" value="1" {comments_notify_checked}> 新评论发布后通知管理员</label>
    <label><input type="checkbox" name="moderation_notify" value="1" {moderation_notify_checked}> 评论进入待审时通知管理员</label>
    <label><input type="checkbox" name="show_avatars" value="1" {show_avatars_checked}> 展示评论头像</label>
    <label>默认头像<select name="avatar_default">
      <option value="mp" {avatar_sel_mp}>神秘人</option>
      <option value="identicon" {avatar_sel_identicon}>Identicon</option>
      <option value="monsterid" {avatar_sel_monsterid}>MonsterID</option>
      <option value="wavatar" {avatar_sel_wavatar}>Wavatar</option>
      <option value="retro" {avatar_sel_retro}>Retro</option>
      <option value="robohash" {avatar_sel_robohash}>RoboHash</option>
    </select></label>
  </section>
  <section><h2>隐私</h2>
    <label>隐私政策页<select name="page_for_privacy_policy">
      <option value="0" {privacy_none_selected}>未设置</option>
      {privacy_page_options}
    </select></label>
  </section>
  <section><h2>展示与链接</h2>
    <label>每页文章数<input name="posts_per_page" type="number" min="1" value="{posts_per_page}"></label>
    <label>首页展示<select name="show_on_front"><option value="posts" {show_posts}>最新文章</option><option value="page" {show_page}>静态页面</option></select></label>
    <label>首页页面 ID<input name="page_on_front" type="number" min="0" value="{page_on_front}"></label>
    <label>文章页 ID<input name="page_for_posts" type="number" min="0" value="{page_for_posts}"></label>
    <label>固定链接结构<input name="permalink_structure" value="{permalink}"></label>
    <label>分类基数<input name="category_base" value="{category_base}"></label>
    <label>标签基数<input name="tag_base" value="{tag_base}"></label>
    <label>时区字符串<input name="timezone_string" value="{timezone}"></label>
    <label>GMT 偏移<input name="gmt_offset" type="number" step="0.5" value="{gmt_offset}"></label>
    <label>日期格式<input name="date_format" value="{date_format}"></label>
    <label>时间格式<input name="time_format" value="{time_format}"></label>
  </section>
  <button type="submit">保存设置</button>
</form>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        title = html_escape(&options.title),
        tagline = html_escape(&options.tagline),
        home = html_escape(&options.home),
        site_url = html_escape(&options.site_url),
        admin_email = html_escape(&options.admin_email),
        blog_public_checked = blog_public_checked,
        default_category = options.default_category,
        thumb_w = options.thumbnail_size_w,
        thumb_h = options.thumbnail_size_h,
        med_w = options.medium_size_w,
        med_h = options.medium_size_h,
        lg_w = options.large_size_w,
        lg_h = options.large_size_h,
        allowed_mimes = html_escape(&options.allowed_upload_mimes),
        default_mimes = crate::models::DEFAULT_ALLOWED_UPLOAD_MIMES,
        comments_per_page = options.comments_per_page,
        asc = selected(options.comment_order == "asc"),
        desc = selected(options.comment_order == "desc"),
        status_open = comment_status_open,
        status_closed = comment_status_closed,
        thread_checked = if options.thread_comments {
            "checked"
        } else {
            ""
        },
        thread_depth = options.thread_comments_depth,
        moderation_checked = if options.comment_moderation {
            "checked"
        } else {
            ""
        },
        previously_checked = if options.comment_previously_approved {
            "checked"
        } else {
            ""
        },
        moderation_keys = html_escape(&options.moderation_keys),
        max_links = options.comment_max_links,
        disallowed_keys = html_escape(&options.disallowed_keys),
        comments_notify_checked = if options.comments_notify {
            "checked"
        } else {
            ""
        },
        moderation_notify_checked = if options.moderation_notify {
            "checked"
        } else {
            ""
        },
        show_avatars_checked = if options.show_avatars { "checked" } else { "" },
        avatar_sel_mp = selected(options.avatar_default == "mp"),
        avatar_sel_identicon = selected(options.avatar_default == "identicon"),
        avatar_sel_monsterid = selected(options.avatar_default == "monsterid"),
        avatar_sel_wavatar = selected(options.avatar_default == "wavatar"),
        avatar_sel_retro = selected(options.avatar_default == "retro"),
        avatar_sel_robohash = selected(options.avatar_default == "robohash"),
        privacy_none_selected = privacy_none_selected,
        privacy_page_options = privacy_page_options,
        posts_per_page = options.posts_per_page,
        show_posts = selected(options.show_on_front == "posts"),
        show_page = selected(options.show_on_front == "page"),
        page_on_front = options.page_on_front,
        page_for_posts = options.page_for_posts,
        permalink = html_escape(&options.permalink_structure),
        category_base = html_escape(&options.category_base),
        tag_base = html_escape(&options.tag_base),
        timezone = html_escape(&options.timezone_string),
        gmt_offset = options.gmt_offset,
        date_format = html_escape(&options.date_format),
        time_format = html_escape(&options.time_format),
    )
}

/// 把术语按分类层级排成树序：分类（`category`）按 `parent_id` 递归缩进，标签保持扁平。
/// 父级缺失的孤儿分类按顶层处理；一期不检测循环引用。
fn build_term_tree(terms: &[TermSummary]) -> Vec<(i32, &TermSummary)> {
    let mut categories: Vec<&TermSummary> =
        terms.iter().filter(|t| t.taxonomy == "category").collect();
    categories.sort_by(|a, b| a.name.cmp(&b.name));
    let tags: Vec<&TermSummary> = terms.iter().filter(|t| t.taxonomy != "category").collect();
    let ids: std::collections::HashSet<i64> = categories.iter().map(|t| t.id).collect();
    let mut out: Vec<(i32, &TermSummary)> = Vec::new();

    fn walk<'a>(
        parent: i64,
        depth: i32,
        cats: &[&'a TermSummary],
        out: &mut Vec<(i32, &'a TermSummary)>,
    ) {
        let mut children: Vec<&&TermSummary> =
            cats.iter().filter(|t| t.parent_id == parent).collect();
        children.sort_by(|a, b| a.name.cmp(&b.name));
        for child in children {
            out.push((depth, *child));
            walk(child.id, depth + 1, cats, out);
        }
    }

    let roots: Vec<&&TermSummary> = categories
        .iter()
        .filter(|t| t.parent_id == 0 || !ids.contains(&t.parent_id))
        .collect();
    for root in roots {
        out.push((0, *root));
        walk(root.id, 1, &categories, &mut out);
    }
    for tag in tags {
        out.push((0, tag));
    }
    out
}

fn render_admin_term_list(taxonomy: Option<&str>, terms: &[TermSummary]) -> String {
    let taxonomy_label = taxonomy.unwrap_or("all");
    let tree = build_term_tree(terms);
    let mut rows = String::new();
    for (depth, term) in &tree {
        let indent = if *depth > 0 {
            format!("{}└ ", "&nbsp;".repeat((*depth as usize) * 2))
        } else {
            String::new()
        };
        rows.push_str(&format!(
            r#"<tr>
  <td>{indent}<a href="/admin/terms/{id}/edit">{name}</a></td>
  <td>{taxonomy}</td>
  <td>{slug}</td>
  <td>{description}</td>
  <td>{count}</td>
  <td><a href="/admin/terms/{id}/edit">编辑</a>
  <form method="post" action="/admin/api/terms/{id}/delete" style="display:inline" onsubmit="return confirm('确认删除该分类/标签？')">
    <button type="submit">删除</button>
  </form></td>
</tr>"#,
            indent = indent,
            id = term.id,
            name = html_escape(&term.name),
            taxonomy = html_escape(&term.taxonomy),
            slug = html_escape(&term.slug),
            description = html_escape(&term.description),
            count = term.count,
        ));
    }
    if rows.is_empty() {
        rows = "<tr><td colspan=\"6\">没有匹配记录。</td></tr>".to_string();
    }

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>分类标签后台</title>
<style>body{{max-width:900px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #eee;padding:10px;text-align:left}}.actions{{margin-bottom:16px}}</style>
<body>
<h1>分类标签后台</h1>
<p class="actions"><a href="/admin/terms/new">新建分类/标签</a> · 类型：{taxonomy_label}</p>
<table><thead><tr><th>名称</th><th>类型</th><th>Slug</th><th>描述</th><th>文章数</th><th>操作</th></tr></thead><tbody>{rows}</tbody></table>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        taxonomy_label = html_escape(taxonomy_label),
        rows = rows
    )
}

fn render_admin_term_form(term: Option<&TermSummary>, parent: Option<&TermSummary>) -> String {
    let is_new = term.is_none();
    let id = term.map(|t| t.id).unwrap_or_default();
    let name = term.map(|t| t.name.as_str()).unwrap_or_default();
    let slug = term.map(|t| t.slug.as_str()).unwrap_or_default();
    let taxonomy = term.map(|t| t.taxonomy.as_str()).unwrap_or("post_tag");
    let description = term.map(|t| t.description.as_str()).unwrap_or_default();
    let parent_id = term
        .map(|t| t.parent_id)
        .unwrap_or(parent.map(|p| p.id).unwrap_or(0));
    let action = if is_new {
        "/admin/api/terms/new".to_string()
    } else {
        format!("/admin/api/terms/{id}/edit", id = id)
    };

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>分类标签编辑</title>
<style>body{{max-width:760px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0}}input,textarea{{width:100%}}textarea{{min-height:120px}}button{{margin-top:16px}}</style>
<body>
<h1>{title}</h1>
<p>最小后台骨架：保存名称、slug、分类/标签类型、描述和父级；批量选择、层级树展示暂缓。</p>
<form method="post" action="{action}">
  <input type="hidden" name="id" value="{id}">
  <label>名称<input name="name" value="{name}"></label>
  <label>Slug<input name="slug" value="{slug}"></label>
  <label>类型<select name="taxonomy"><option value="category" {category}>分类</option><option value="post_tag" {tag}>标签</option></select></label>
  <label>描述<textarea name="description">{description}</textarea></label>
  <label>父级 ID<input name="parent_id" value="{parent_id}"></label>
  <button type="submit">保存</button>
</form>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        title = if is_new {
            "新建分类/标签"
        } else {
            "编辑分类/标签"
        },
        action = action,
        id = id,
        name = html_escape(name),
        slug = html_escape(slug),
        description = description,
        parent_id = parent_id,
        category = selected(taxonomy == "category"),
        tag = selected(taxonomy == "post_tag"),
    )
}

fn render_admin_user_list(
    users: &[AdminUserView],
    filter: &repo::AdminUserFilter,
    all_users: &[AdminUserView],
    page: i64,
    total: i64,
    total_pages: i64,
    suffix: &str,
) -> String {
    let mut rows = String::new();
    for user in users {
        let roles = user
            .roles
            .iter()
            .map(|role| role_label(role))
            .collect::<Vec<_>>()
            .join("、");
        // 内容接收者候选排除被删用户自己；ID=1 主管理员也不提供删除入口。
        let mut reassign_options = String::from(r#"<option value="0">内容保留（无主）</option>"#);
        for candidate in all_users {
            if candidate.id == user.id {
                continue;
            }
            reassign_options.push_str(&format!(
                r#"<option value="{id}">{name}</option>"#,
                id = candidate.id,
                name = html_escape(&candidate.user_login),
            ));
        }
        let delete_form = if user.id == 1 {
            String::from("<span>主管理员</span>")
        } else {
            format!(
                r#"<form method="post" action="/admin/api/users/{id}/delete" style="display:inline"
    onsubmit="return confirm('确认删除用户 {login}？')">
    <select name="reassign_to">{options}</select>
    <button type="submit">删除</button>
  </form>"#,
                id = user.id,
                login = html_escape(&user.user_login),
                options = reassign_options,
            )
        };
        rows.push_str(&format!(
            r#"<tr>
  <td><a href="/admin/users/{id}/edit">{login}</a></td>
  <td>{email}</td>
  <td>{display_name}</td>
  <td>{nicename}</td>
  <td>{roles}</td>
  <td><a href="/admin/users/{id}/edit">编辑</a> {delete_form}</td>
</tr>"#,
            id = user.id,
            login = html_escape(&user.user_login),
            email = html_escape(&user.user_email),
            display_name = html_escape(&user.display_name),
            nicename = html_escape(&user.user_nicename),
            roles = html_escape(&roles),
            delete_form = delete_form,
        ));
    }
    if rows.is_empty() {
        rows = "<tr><td colspan=\"6\">没有匹配记录。</td></tr>".to_string();
    }

    let mut role_options = String::from(r#"<option value="">全部角色</option>"#);
    for (value, label) in ADMIN_ROLE_CHOICES {
        let selected = if filter.role.as_deref() == Some(value) {
            " selected"
        } else {
            ""
        };
        role_options.push_str(&format!(
            r#"<option value="{value}"{selected}>{label}（{value}）</option>"#
        ));
    }
    let pagination = post_pagination_links("/admin/users", page, total_pages, suffix);

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>用户后台</title>
<style>body{{max-width:960px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #eee;padding:10px;text-align:left}}.actions{{margin-bottom:16px}}.filters{{margin-bottom:16px;padding:12px;background:#fafafa;border:1px solid #eee;border-radius:6px}}</style>
<body>
<h1>用户后台</h1>
<p class="actions"><a href="/admin/users/new">新建用户</a> · <a href="/admin/profile">我的资料</a> · 共 {total} 个用户</p>
<form method="get" action="/admin/users" class="filters">
  <label>关键词 <input name="q" value="{keyword}" placeholder="登录名 / 邮箱 / 显示名"></label>
  <label>角色 <select name="role">{role_options}</select></label>
  <button type="submit">筛选</button> <a href="/admin/users">清除筛选</a>
</form>
<table><thead><tr><th>登录名</th><th>邮箱</th><th>显示名</th><th>昵称</th><th>角色</th><th>操作</th></tr></thead><tbody>{rows}</tbody></table>
{pagination}
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/comments">评论</a> · <a href="/admin/media">媒体</a> · <a href="/admin/users">用户</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        total = total,
        keyword = html_escape(filter.keyword.as_deref().unwrap_or("")),
        role_options = role_options,
        rows = rows,
        pagination = pagination,
    )
}

/// 个人资料表单：登录名只读展示，其余字段可改；改口令需填当前密码。
fn render_admin_profile(user: &AdminUserView, saved: bool) -> String {
    let notice = if saved {
        r#"<p class="ok">资料已保存。</p>"#
    } else {
        ""
    };
    let roles = user
        .roles
        .iter()
        .map(|role| role_label(role))
        .collect::<Vec<_>>()
        .join("、");
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>我的资料</title>
<style>body{{max-width:640px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:10px 0 4px}}input[type=text],input[type=email],input[type=password],textarea{{width:100%;padding:6px;box-sizing:border-box}}.ok{{color:#1a7f37}}fieldset{{margin:16px 0;padding:12px;border:1px solid #eee;border-radius:6px}}</style>
<body>
<h1>我的资料</h1>
{notice}
<form method="post" action="/admin/profile">
  <label>登录名（不可修改）</label><input type="text" value="{login}" disabled>
  <label>角色（由管理员分配）</label><input type="text" value="{roles}" disabled>
  <label>显示名</label><input type="text" name="display_name" value="{display_name}" required>
  <label>邮箱</label><input type="email" name="user_email" value="{email}" required>
  <label>昵称</label><input type="text" name="nickname" value="{nickname}">
  <label>名</label><input type="text" name="first_name" value="{first_name}">
  <label>姓</label><input type="text" name="last_name" value="{last_name}">
  <label>简介</label><textarea name="description" rows="4">{description}</textarea>
  <fieldset>
    <legend>修改密码（不需要改就留空）</legend>
    <label>当前密码</label><input type="password" name="current_password" autocomplete="current-password">
    <label>新密码</label><input type="password" name="new_password" autocomplete="new-password">
    <label>确认新密码</label><input type="password" name="confirm_password" autocomplete="new-password">
  </fieldset>
  <p><button type="submit">保存资料</button> · <a href="/admin">返回仪表盘</a></p>
</form>
</body></html>"#,
        notice = notice,
        login = html_escape(&user.user_login),
        roles = html_escape(&roles),
        display_name = html_escape(&user.display_name),
        email = html_escape(&user.user_email),
        nickname = html_escape(&user.nickname),
        first_name = html_escape(&user.first_name),
        last_name = html_escape(&user.last_name),
        description = html_escape(&user.description),
    )
}

/// 资料提交失败的统一返回：400 + 原因 + 返回链接（保留已填内容不在本期范围）。
fn profile_error_page(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Html(format!(
            r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>资料未保存</title>
<body><p>资料未保存：{message}</p><p><a href="/admin/profile">返回我的资料</a></p></body></html>"#,
            message = html_escape(message),
        )),
    )
        .into_response()
}

fn render_admin_user_form(user: Option<&AdminUserView>) -> String {
    let is_new = user.is_none();
    let id = user.map(|u| u.id).unwrap_or_default();
    let login = user.map(|u| u.user_login.as_str()).unwrap_or_default();
    let email = user.map(|u| u.user_email.as_str()).unwrap_or_default();
    let display_name = user.map(|u| u.display_name.as_str()).unwrap_or_default();
    let nickname = user.map(|u| u.nickname.as_str()).unwrap_or_default();
    let first_name = user.map(|u| u.first_name.as_str()).unwrap_or_default();
    let last_name = user.map(|u| u.last_name.as_str()).unwrap_or_default();
    let description = user.map(|u| u.description.as_str()).unwrap_or_default();
    let current_role = user
        .and_then(|u| u.roles.first())
        .map(|r| r.as_str())
        .unwrap_or("subscriber");
    let action = if is_new {
        "/admin/api/users/new".to_string()
    } else {
        format!("/admin/api/users/{id}/edit", id = id)
    };

    let role_options = USER_ROLES
        .iter()
        .map(|(role, label)| {
            format!(
                r#"<option value="{role}" {selected}>{label}</option>"#,
                role = role,
                label = html_escape(label),
                selected = selected(current_role == *role),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let login_field = if is_new {
        r#"<label>登录名<input name="user_login" value="{login}" required></label>"#
            .replace("{login}", &html_escape(login))
    } else {
        format!(
            r#"<label>登录名<input value="{login}" disabled></label>"#,
            login = html_escape(login)
        )
    };
    let password_hint = if is_new {
        r#"<label>密码<input name="password" type="password" autocomplete="new-password" required></label>"#
    } else {
        r#"<label>新密码（留空则不修改）<input name="password" type="password" autocomplete="new-password"></label>"#
    };
    // 昵称 / 名 / 姓 / 简介仅编辑资料页收集；新建用户由仓库回退登录名作昵称。
    let profile_fields = if is_new {
        String::new()
    } else {
        format!(
            r#"  <label>昵称<input name="nickname" value="{nickname}"></label>
  <label>名<input name="first_name" value="{first_name}"></label>
  <label>姓<input name="last_name" value="{last_name}"></label>
  <label>简介<textarea name="description">{description}</textarea></label>"#,
            nickname = html_escape(nickname),
            first_name = html_escape(first_name),
            last_name = html_escape(last_name),
            description = html_escape(description),
        )
    };

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>{title}</title>
<style>body{{max-width:760px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0}}input,select,textarea{{width:100%}}button{{margin-top:16px}}</style>
<body>
<h1>{title}</h1>
<form method="post" action="{action}">
  {login_field}
  <label>邮箱<input name="user_email" type="email" value="{email}"></label>
  <label>显示名<input name="display_name" value="{display_name}"></label>
{profile_fields}
  <label>角色<select name="role">{role_options}</select></label>
  {password_hint}
  <button type="submit">保存</button>
</form>
<p><a href="/admin/users">返回用户列表</a></p>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        title = if is_new {
            "新建用户"
        } else {
            "编辑用户"
        },
        action = action,
        email = html_escape(email),
        display_name = html_escape(display_name),
        profile_fields = profile_fields,
        role_options = role_options,
        login_field = login_field,
        password_hint = password_hint,
    )
}

fn truncate_chars(input: &str, limit: usize) -> String {
    let mut chars = input.chars();
    let collected: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn render_admin_dashboard(summary: &DashboardSummary, offset_minutes: i32) -> String {
    let post_items: String = summary
        .recent_posts
        .iter()
        .map(|post| {
            format!(
                r#"<li><a href="/admin/posts/{id}/edit">{title}</a> <span class="meta">({status} · {date})</span></li>"#,
                id = post.id,
                title = html_escape(&post.title),
                status = html_escape(&post.status),
                date = html_escape(&date_fmt::to_local(&post.modified, offset_minutes)),
            )
        })
        .collect();
    let comment_items: String = summary
        .recent_comments
        .iter()
        .map(|comment| {
            format!(
                r#"<li><strong>{author}</strong> 评论于 <a href="/admin/comments">{post_title}</a> <span class="meta">({date})</span><div class="meta">{content}</div></li>"#,
                author = html_escape(&comment.author),
                post_title = html_escape(&comment.post_title),
                date = html_escape(&date_fmt::to_local(&comment.date, offset_minutes)),
                content = html_escape(&truncate_chars(&comment.content, 60)),
            )
        })
        .collect();
    let attachment_items: String = summary
        .recent_attachments
        .iter()
        .map(|attachment| {
            format!(
                r#"<li><a href="/admin/media/{id}/edit">{title}</a> <span class="meta">({mime} · {date})</span></li>"#,
                id = attachment.id,
                title = html_escape(&attachment.title),
                mime = html_escape(&attachment.mime_type),
                date = html_escape(&date_fmt::to_local(&attachment.date, offset_minutes)),
            )
        })
        .collect();

    let empty_posts = if post_items.is_empty() {
        "<li class=\"meta\">暂无文章。</li>".to_string()
    } else {
        post_items
    };
    let empty_comments = if comment_items.is_empty() {
        "<li class=\"meta\">暂无评论。</li>".to_string()
    } else {
        comment_items
    };
    let empty_attachments = if attachment_items.is_empty() {
        "<li class=\"meta\">暂无媒体。</li>".to_string()
    } else {
        attachment_items
    };

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>后台仪表盘</title>
<style>body{{max-width:900px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}.cards{{display:flex;gap:16px;flex-wrap:wrap;margin:16px 0}}.card{{flex:1;min-width:160px;border:1px solid #eee;border-radius:8px;padding:16px}}.card .num{{font-size:28px;font-weight:700}}.card a{{text-decoration:none;color:inherit}}h2{{font-size:16px;margin:24px 0 8px}}ul{{margin:0;padding-left:20px}}li{{margin:6px 0}}.meta{{color:#666;font-size:13px}}</style>
<body>
<h1>后台仪表盘</h1>
<div class="cards">
  <a class="card" href="/admin/posts"><div class="num">{post_count}</div><div>文章</div></a>
  <a class="card" href="/admin/posts?post_type=page"><div class="num">{page_count}</div><div>页面</div></a>
  <a class="card" href="/admin/comments"><div class="num">{comment_count}</div><div>评论</div></a>
  <a class="card" href="/admin/media"><div class="num">{attachment_count}</div><div>媒体</div></a>
</div>
<h2>最近文章</h2><ul>{recent_posts}</ul>
<h2>最近评论</h2><ul>{recent_comments}</ul>
<h2>最近媒体</h2><ul>{recent_attachments}</ul>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/comments">评论</a> · <a href="/admin/media">媒体</a> · <a href="/admin/users">用户</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        post_count = summary.post_count,
        page_count = summary.page_count,
        comment_count = summary.comment_count,
        attachment_count = summary.attachment_count,
        recent_posts = empty_posts,
        recent_comments = empty_comments,
        recent_attachments = empty_attachments,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_admin_post_list(
    filter: &AdminPostFilter,
    posts: &[PostRow],
    sticky: &[i64],
    authors: &[AdminUserView],
    terms: &[TermSummary],
    page: i64,
    total: i64,
    total_pages: i64,
    suffix: &str,
    offset_minutes: i32,
    recycle_bin: bool,
) -> String {
    let post_type = filter.post_type.as_str();
    let status_label = filter.status.as_deref().unwrap_or("all");
    let mut rows = String::new();
    for post in posts {
        let is_sticky = sticky.contains(&post.id);
        let sticky_form = if post.post_type == "post" && post.status != "trash" {
            if is_sticky {
                format!(
                    r#"<form method="post" action="/admin/api/posts/{id}/unsticky" style="display:inline">
    <button type="submit">取消置顶</button>
  </form>"#,
                    id = post.id,
                )
            } else {
                format!(
                    r#"<form method="post" action="/admin/api/posts/{id}/sticky" style="display:inline">
    <button type="submit">置顶</button>
  </form>"#,
                    id = post.id,
                )
            }
        } else {
            String::new()
        };
        let actions = if post.status == "trash" {
            format!(
                r#"<form method="post" action="/admin/api/posts/{id}/restore" style="display:inline">
    <button type="submit">恢复</button>
  </form>
  <form method="post" action="/admin/api/posts/{id}/delete" style="display:inline" onsubmit="return confirm('确认永久删除？此操作不可恢复！')">
    <button type="submit">永久删除</button>
  </form>"#,
                id = post.id,
            )
        } else if recycle_bin {
            format!(
                r#"<form method="post" action="/admin/api/posts/{id}/trash" style="display:inline" onsubmit="return confirm('确认移入回收站？')">
    <button type="submit">移入回收站</button>
  </form>"#,
                id = post.id,
            )
        } else {
            // 回收站被禁用（`EMPTY_TRASH_DAYS=0`）时按钮即永久删除，文案与确认语对齐实际效果。
            format!(
                r#"<form method="post" action="/admin/api/posts/{id}/trash" style="display:inline" onsubmit="return confirm('回收站已禁用（EMPTY_TRASH_DAYS=0），确认永久删除？此操作不可恢复！')">
    <button type="submit">永久删除</button>
  </form>"#,
                id = post.id,
            )
        };
        let sticky_badge = if is_sticky { " · 置顶" } else { "" };
        rows.push_str(&format!(
            r#"<tr>
  <td><input type="checkbox" class="bulk-id" value="{id}"></td>
  <td><a href="/admin/posts/{id}/edit">{title}</a>{badge}</td>
  <td>{status}</td>
  <td>{type_}</td>
  <td>{date}</td>
  <td><a href="/admin/posts/{id}/edit">编辑</a>
  · <a href="/admin/posts/{id}/quick-edit">快速编辑</a>
  {sticky_form}
  {actions}</td>
</tr>"#,
            id = post.id,
            title = html_escape(&post.title),
            badge = sticky_badge,
            status = html_escape(&post.status),
            type_ = html_escape(&post.post_type),
            date = html_escape(&date_fmt::to_local(&post.modified, offset_minutes)),
            sticky_form = sticky_form,
            actions = actions,
        ));
    }
    if rows.is_empty() {
        rows = "<tr><td colspan=\"6\">没有匹配记录。</td></tr>".to_string();
    }
    let pagination = post_pagination_links("/admin/posts", page, total_pages, suffix);
    let filters = render_admin_post_filters(filter, authors, terms);
    let bulk = render_admin_post_bulk_actions(filter, suffix, recycle_bin);

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>后台文章列表</title>
<style>body{{max-width:900px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #eee;padding:10px;text-align:left}}.actions{{margin-bottom:16px}}.filters{{margin-bottom:16px;padding:12px;background:#fafafa;border:1px solid #eee;border-radius:6px}}.filters label{{margin-right:12px}}.bulk{{margin:12px 0;padding:10px;background:#fafafa;border:1px solid #eee;border-radius:6px}}</style>
<body>
<h1>后台文章列表</h1>
<p class="actions"><a href="/admin/posts/new">新建文章</a> · 类型：{post_type} · 状态：{status_label} · 共 {total} 条</p>
{filters}
{bulk}
<table><thead><tr><th><input type="checkbox" onclick="document.querySelectorAll('.bulk-id').forEach(function(b){{b.checked=this.checked}},this)"></th><th>标题</th><th>状态</th><th>类型</th><th>修改时间</th><th>操作</th></tr></thead><tbody>{rows}</tbody></table>
{pagination}
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        post_type = html_escape(post_type),
        status_label = html_escape(status_label),
        total = total,
        filters = filters,
        bulk = bulk,
        rows = rows,
        pagination = pagination,
    )
}

/// 后台文章列表的筛选面板（G-09）：关键词 / 作者 / 分类 / 状态 / 日期区间，全部走 GET 参数。
fn render_admin_post_filters(
    filter: &AdminPostFilter,
    authors: &[AdminUserView],
    terms: &[TermSummary],
) -> String {
    let status_options = [
        ("all", "全部"),
        ("publish", "已发布"),
        ("draft", "草稿"),
        ("pending", "待审"),
        ("future", "定时"),
        ("private", "私密"),
        ("trash", "回收站"),
    ];
    let current_status = filter.status.as_deref().unwrap_or("all");
    let mut status_select = String::new();
    for (value, label) in status_options {
        let selected = if current_status == value {
            " selected"
        } else {
            ""
        };
        status_select.push_str(&format!(
            r#"<option value="{value}"{selected}>{label}</option>"#
        ));
    }

    let mut author_select = String::from(r#"<option value="">全部作者</option>"#);
    for author in authors {
        let selected = if filter.author_id == Some(author.id) {
            " selected"
        } else {
            ""
        };
        let label = if author.display_name.trim().is_empty() {
            author.user_login.clone()
        } else {
            author.display_name.clone()
        };
        author_select.push_str(&format!(
            r#"<option value="{id}"{selected}>{label}</option>"#,
            id = author.id,
            selected = selected,
            label = html_escape(&label),
        ));
    }

    let mut term_select = String::from(r#"<option value="">全部分类</option>"#);
    for term in terms {
        let selected = if filter.term_id == Some(term.id) {
            " selected"
        } else {
            ""
        };
        term_select.push_str(&format!(
            r#"<option value="{id}"{selected}>{name}</option>"#,
            id = term.id,
            selected = selected,
            name = html_escape(&term.name),
        ));
    }

    let type_input = if filter.post_type == "post" {
        String::new()
    } else {
        format!(
            r#"<input type="hidden" name="post_type" value="{value}">"#,
            value = html_escape(&filter.post_type)
        )
    };
    let clear_href = if filter.post_type == "post" {
        "/admin/posts".to_string()
    } else {
        format!(
            "/admin/posts?post_type={}",
            util::url_encode(&filter.post_type)
        )
    };
    // 日期输入框只认 `YYYY-MM-DD`，带时间的既有值截前 10 字符回填。
    let date_part = |value: &Option<String>| -> String {
        value
            .as_deref()
            .map(|v| v.chars().take(10).collect::<String>())
            .unwrap_or_default()
    };

    format!(
        r#"<form method="get" action="/admin/posts" class="filters">
  {type_input}
  <label>关键词 <input name="q" value="{keyword}" placeholder="标题或正文"></label>
  <label>作者 <select name="author">{author_select}</select></label>
  <label>分类 <select name="category">{term_select}</select></label>
  <label>状态 <select name="status">{status_select}</select></label>
  <label>从 <input type="date" name="after" value="{after}"></label>
  <label>到 <input type="date" name="before" value="{before}"></label>
  <button type="submit">筛选</button> <a href="{clear_href}">清除筛选</a>
</form>"#,
        type_input = type_input,
        keyword = html_escape(filter.keyword.as_deref().unwrap_or("")),
        author_select = author_select,
        term_select = term_select,
        status_select = status_select,
        after = date_part(&filter.after_date),
        before = date_part(&filter.before_date),
        clear_href = html_escape(&clear_href),
    )
}

/// 后台文章列表的批量操作条（G-10）：勾选行后按 `action` 一次性提交到 `/admin/api/posts/bulk`。
///
/// `recycle_bin` 为 false（`EMPTY_TRASH_DAYS=0`，回收站禁用）时批量「移入回收站」实际是永久删除，
/// 下拉文案同步改成「永久删除（回收站已禁用）」，避免与下面的 `delete` 项混淆。
fn render_admin_post_bulk_actions(
    filter: &AdminPostFilter,
    suffix: &str,
    recycle_bin: bool,
) -> String {
    let _ = filter;
    let trash_option = if recycle_bin {
        r#"<option value="trash">移入回收站</option>"#.to_string()
    } else {
        r#"<option value="trash">永久删除（回收站已禁用）</option>"#.to_string()
    };
    let submit_script = "var v=[];document.querySelectorAll('.bulk-id').forEach(function(b){if(b.checked){v.push(b.value)}});\
if(v.length===0){alert('请先勾选要处理的文章');return false;}\
document.getElementById('bulk-ids').value=v.join(',');\
return confirm('确认对勾选的 '+v.length+' 篇文章执行批量操作？');";
    format!(
        r#"<form id="bulk-form" method="post" action="/admin/api/posts/bulk" class="bulk"
  onsubmit="{submit_script}">
  批量操作：
  <select name="action">
    {trash_option}
    <option value="restore">从回收站恢复</option>
    <option value="delete">永久删除</option>
    <option value="sticky">置顶</option>
    <option value="unsticky">取消置顶</option>
  </select>
  <input type="hidden" name="ids" id="bulk-ids" value="">
  <input type="hidden" name="return_to" value="/admin/posts?paged=1{suffix}">
  <button type="submit">执行</button>
  <small>先在上表勾选目标文章</small>
</form>"#,
        submit_script = submit_script,
        trash_option = trash_option,
        suffix = html_escape(suffix),
    )
}

/// 递归渲染单个评论节点；`depth` 从 1 起，达到 `max_depth` 后不再向下嵌套子回复。
fn render_comment_node(
    node: &models::CommentNode,
    options: &SiteOptions,
    depth: i64,
    max_depth: i64,
    offset_minutes: i32,
) -> String {
    let comment = &node.comment;
    let formatted = date_fmt::format_datetime(
        &comment.date,
        offset_minutes,
        &options.date_format,
        &options.time_format,
    );
    let children_html = if depth < max_depth && !node.children.is_empty() {
        let inner: Vec<String> = node
            .children
            .iter()
            .map(|child| render_comment_node(child, options, depth + 1, max_depth, offset_minutes))
            .collect();
        format!("<ul>{}</ul>", inner.join(""))
    } else {
        String::new()
    };
    let author_label = html_escape(&comment.author);
    let avatar_html = if options.show_avatars {
        let avatar = html_escape(&util::gravatar_url(
            &comment.email,
            util::GRAVATAR_DEFAULT_SIZE,
            &options.avatar_default,
        ));
        format!("<img class=\"avatar\" src=\"{avatar}\" alt=\"{author_label}\"> ")
    } else {
        String::new()
    };
    format!(
        r#"<li>{avatar_html}<strong>{author}</strong> · {} <a href="?replyto={cid}">回复</a><p>{}</p>{}</li>"#,
        html_escape(&formatted),
        html_escape(&comment.content),
        children_html,
        avatar_html = avatar_html,
        author = author_label,
        cid = comment.id,
    )
}

/// 前台评论分页导航；保留文章上下文与待审提示参数。
fn comment_front_pagination(base: &str, page: i64, total_pages: i64, awaiting: bool) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let notice_part = if awaiting { "&comment=awaiting" } else { "" };
    let mut links = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?comment_page={prev}{notice}">上一页</a>"#,
            base = html_escape(base),
            prev = page - 1,
            notice = notice_part
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?comment_page={next}{notice}">下一页</a>"#,
            base = html_escape(base),
            next = page + 1,
            notice = notice_part
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

/// 后台评论列表分页导航；保留当前状态筛选。
fn comment_pagination_links(
    base: &str,
    page: i64,
    total_pages: i64,
    status: Option<&str>,
) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let status_part = match status.map(str::trim) {
        Some(s) if !s.is_empty() => format!("&status={}", util::url_encode(s)),
        _ => String::new(),
    };
    let mut links = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?paged={prev}{status}">上一页</a>"#,
            base = html_escape(base),
            prev = page - 1,
            status = status_part
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?paged={next}{status}">下一页</a>"#,
            base = html_escape(base),
            next = page + 1,
            status = status_part
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

/// 后台文章列表分页导航；保留类型与状态筛选。
/// 后台列表分页链接：`suffix` 是已 URL 编码的附加筛选串（带前导 `&`，不含 `page`），
/// 保证翻页时筛选条件不丢。
fn post_pagination_links(base: &str, page: i64, total_pages: i64, suffix: &str) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let mut links = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?paged={prev}{suffix}">上一页</a>"#,
            base = html_escape(base),
            prev = page - 1,
            suffix = suffix,
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?paged={next}{suffix}">下一页</a>"#,
            base = html_escape(base),
            next = page + 1,
            suffix = suffix,
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

fn render_admin_comment_list(
    records: &[CommentSummary],
    _error: Option<&str>,
    status: Option<&str>,
    page: i64,
    total_pages: i64,
    offset_minutes: i32,
) -> String {
    let current = status.map(str::trim).unwrap_or("all");
    let opt = |opt: &str| if current == opt { "selected" } else { "" };
    let rows: Vec<String> = records
        .iter()
        .map(|c| {
            let post_link = if c.post_id > 0 {
                let label = if c.post_title.is_empty() {
                    format!("文章 {}", c.post_id)
                } else {
                    c.post_title.clone()
                };
                format!(
                    r#"<a href="/admin/posts/{pid}/edit">{label}</a>"#,
                    pid = c.post_id,
                    label = html_escape(&label)
                )
            } else {
                "—".to_string()
            };
            let badge = comment_status_badge(&c.approved);
            let approve_action = if c.approved == "1" {
                format!(
                    r#"<form method="post" action="/admin/api/comments/{id}/unapprove" style="display:inline" onsubmit="return confirm('确认驳回该评论？')"><button type="submit">驳回</button></form>"#,
                    id = c.id,
                )
            } else {
                format!(
                    r#"<form method="post" action="/admin/api/comments/{id}/approve" style="display:inline"><button type="submit">批准</button></form>"#,
                    id = c.id,
                )
            };
            // 垃圾箱动作（D-4）：非垃圾箱状态给「移入垃圾箱」，垃圾箱状态给「还原」（回到待审）。
            let trash_action = if c.approved == "trash" {
                format!(
                    r#"<form method="post" action="/admin/api/comments/{id}/untrash" style="display:inline" onsubmit="return confirm('确认从垃圾箱还原该评论（还原为待审）？')"><button type="submit">还原</button></form>"#,
                    id = c.id,
                )
            } else {
                format!(
                    r#"<form method="post" action="/admin/api/comments/{id}/trash" style="display:inline" onsubmit="return confirm('确认把该评论移入垃圾箱？')"><button type="submit">移入垃圾箱</button></form>"#,
                    id = c.id,
                )
            };
            let action = format!(
                r#"{approve} {trash_action} <a href="/admin/comments/{id}/edit">编辑</a> <form method="post" action="/admin/api/comments/{id}/delete" style="display:inline" onsubmit="return confirm('确认永久删除该评论？')"><button type="submit">删除</button></form>"#,
                approve = approve_action,
                trash_action = trash_action,
                id = c.id,
            );
            format!(
                r#"<tr>
<td>{id}</td>
<td>{post}</td>
<td>{author}</td>
<td>{date}</td>
<td>{content}</td>
<td>{badge}</td>
<td>{action}</td>
</tr>"#,
                id = c.id,
                post = post_link,
                author = html_escape(&c.author),
                date = html_escape(&date_fmt::to_local(&c.date, offset_minutes)),
                content = html_escape(&c.content),
                badge = badge,
                action = action,
            )
        })
        .collect();
    let rows_html = if rows.is_empty() {
        "<tr><td colspan=\"7\">暂无评论。</td></tr>".to_string()
    } else {
        rows.join("\n")
    };
    let pagination = comment_pagination_links("/admin/comments", page, total_pages, status);

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>后台评论列表</title>
<style>body{{max-width:1100px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #eee;padding:10px;text-align:left;vertical-align:top}}.badge{{display:inline-block;padding:2px 8px;border-radius:6px;font-size:12px}}.badge-approved{{background:#e6f4ea;color:#1a7f37}}.badge-pending{{background:#fef3e2;color:#b45309}}form.filter{{margin:0 0 16px}}.pagination{{margin-top:16px}}</style>
<body>
<h1>后台评论列表</h1>
<form class="filter" method="get" action="/admin/comments">
  <label>状态
    <select name="status">
      <option value="all" {sel_all}>全部</option>
      <option value="approved" {sel_approved}>已审</option>
      <option value="pending" {sel_pending}>待审</option>
      <option value="spam" {sel_spam}>垃圾</option>
      <option value="trash" {sel_trash}>回收站</option>
    </select>
  </label>
  <button type="submit">筛选</button>
</form>
<table>
<thead><tr><th>ID</th><th>文章</th><th>作者</th><th>日期</th><th>内容</th><th>状态</th><th>操作</th></tr></thead>
<tbody>{rows_html}</tbody>
</table>
{pagination}
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/comments">评论</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        sel_all = opt("all"),
        sel_approved = opt("approved"),
        sel_pending = opt("pending"),
        sel_spam = opt("spam"),
        sel_trash = opt("trash"),
        rows_html = rows_html,
        pagination = pagination,
    )
}

fn render_admin_comment_edit_form(comment: &CommentSummary) -> String {
    let author = html_escape(&comment.author);
    let content = html_escape(&comment.content);
    let post_label = if comment.post_title.is_empty() {
        format!("文章 {}", comment.post_id)
    } else {
        comment.post_title.clone()
    };
    let status = comment_status_badge(&comment.approved);
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>编辑评论</title>
<style>body{{max-width:720px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:10px 0}}input,textarea{{width:100%}}.badge{{display:inline-block;padding:2px 8px;border-radius:6px;font-size:12px}}</style>
<body>
<h1>编辑评论</h1>
<p>所属：{post_label} · 状态：{status}</p>
<form method="post" action="/admin/api/comments/{id}/edit">
  <label>作者<input name="author" value="{author}"></label>
  <label>内容<textarea name="content" rows="6">{content}</textarea></label>
  <button type="submit">保存</button>
  <a href="/admin/comments">取消</a>
</form>
<p><a href="/admin/comments">返回评论列表</a></p>
</body></html>"#,
        id = comment.id,
        post_label = html_escape(&post_label),
        author = author,
        content = content,
        status = status,
    )
}

/// 封面挑选器中可挂接的图片附件（仅用于后台编辑页渲染）。
struct CoverCandidate {
    id: i64,
    title: String,
    alt: String,
    url: String,
}

fn build_cover_candidates(records: &[AttachmentRecord]) -> Vec<CoverCandidate> {
    records
        .iter()
        .filter(|r| r.mime_type.starts_with("image/"))
        .map(|r| CoverCandidate {
            id: r.id,
            title: r.title.clone(),
            alt: r.alt.clone(),
            url: if r.file_path.is_empty() {
                String::new()
            } else {
                format!("/wp-content/uploads/{}", r.file_path)
            },
        })
        .collect()
}

async fn list_cover_candidates(state: &AppState, query: &CoverQuery) -> CoverPickerState {
    let keyword = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let page = query.page.unwrap_or(1).max(1);
    let total = state
        .repo
        .count_attachments(keyword.as_deref())
        .await
        .unwrap_or(0);
    let total_pages = (total + COVER_PER_PAGE - 1) / COVER_PER_PAGE.max(1);
    // 封面候选是编辑页内的内嵌网格，越界时钳到末页（WP 媒体弹窗同样钳页，不在弹窗里跳转）。
    let page = if total_pages > 0 {
        page.min(total_pages)
    } else {
        1
    };
    let offset = (page - 1) * COVER_PER_PAGE;
    let records = state
        .repo
        .list_attachments(keyword.as_deref(), COVER_PER_PAGE, offset)
        .await
        .unwrap_or_default();
    let candidates = build_cover_candidates(&records);
    CoverPickerState {
        candidates,
        keyword: keyword.unwrap_or_default(),
        page,
        total_pages,
    }
}

/// 渲染封面候选网格的分页导航；链接回到编辑页自身，并保留当前关键词。
fn cover_pagination_links(base: &str, page: i64, total_pages: i64, q: &str) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let q_part = if q.is_empty() {
        String::new()
    } else {
        format!("&q={}", util::url_encode(q))
    };
    let mut links = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?paged={prev}{q}">上一页</a>"#,
            base = html_escape(base),
            prev = page - 1,
            q = q_part
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?paged={next}{q}">下一页</a>"#,
            base = html_escape(base),
            next = page + 1,
            q = q_part
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!(
            "<nav class=\"pagination cover-pagination\">{}</nav>",
            links.join(" ")
        )
    }
}

fn render_term_checkbox(term: &TermSummary, checked: bool) -> String {
    let checked_attr = if checked { "checked" } else { "" };
    format!(
        r#"<label class="term-check"><input type="checkbox" name="terms" value="{id}" {checked}> {name}</label>"#,
        id = term.id,
        checked = checked_attr,
        name = html_escape(&term.name),
    )
}

fn render_admin_post_quick_edit_form(
    post: &PostRow,
    selected: &[TermSummary],
    all_terms: &[TermSummary],
    offset_minutes: i32,
) -> String {
    let selected_ids: std::collections::HashSet<i64> = selected.iter().map(|t| t.id).collect();
    let categories: Vec<&TermSummary> = all_terms
        .iter()
        .filter(|t| t.taxonomy == "category")
        .collect();
    let tags: Vec<&TermSummary> = all_terms
        .iter()
        .filter(|t| t.taxonomy != "category")
        .collect();

    let category_boxes = categories
        .iter()
        .map(|t| render_term_checkbox(t, selected_ids.contains(&t.id)))
        .collect::<Vec<_>>()
        .join("\n");
    let tag_boxes = tags
        .iter()
        .map(|t| render_term_checkbox(t, selected_ids.contains(&t.id)))
        .collect::<Vec<_>>()
        .join("\n");

    let opt = |value: &str| -> &str { if post.status == value { "selected" } else { "" } };
    let title = html_escape(&post.title);
    let slug = html_escape(&post.slug);
    // 定时时刻按站点本地时间回显，空值表示未排期。
    let scheduled_local = if post.status == "future" {
        site_time::utc_to_local_input(&post.date, offset_minutes)
    } else {
        String::new()
    };

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>快速编辑文章</title>
<style>body{{max-width:720px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:10px 0}}input,select{{width:100%}}.term-check{{display:inline-block;margin:4px 12px 4px 0}}fieldset{{margin:12px 0}}button{{margin-top:16px}}</style>
<body>
<h1>快速编辑：{title}</h1>
<form id="quick-edit-form" data-id="{id}">
  <label>标题<input name="title" value="{title}"></label>
  <label>Slug<input name="slug" value="{slug}"></label>
  <label>状态<select name="status">
    <option value="publish" {publish}>已发布</option>
    <option value="draft" {draft}>草稿</option>
    <option value="pending" {pending}>待审</option>
    <option value="future" {future}>定时</option>
  </select></label>
  <label>定时发布时刻（站点本地时间）<input name="scheduled_at" type="datetime-local" step="60" value="{scheduled_local}"></label>
  <fieldset><legend>分类</legend>
    {category_boxes}
  </fieldset>
  <fieldset><legend>标签</legend>
    {tag_boxes}
  </fieldset>
  <button type="submit">保存</button>
  <a href="/admin/posts">取消</a>
</form>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
<script>
(function(){{
  var form = document.getElementById('quick-edit-form');
  form.addEventListener('submit', function(e){{
    e.preventDefault();
    var data = new FormData(form);
    var terms = [];
    data.getAll('terms').forEach(function(v){{ terms.push(Number(v)); }});
    var body = {{
      title: data.get('title') || '',
      slug: data.get('slug') || '',
      status: data.get('status') || 'draft',
      terms: terms,
      scheduled_at: data.get('scheduled_at') || null
    }};
    if (body.status === 'future' && !body.scheduled_at) {{
      alert('状态为「定时」时必须填写发布日期');
      return;
    }}
    fetch('/admin/api/posts/' + form.dataset.id + '/quick-edit', {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json' }},
      body: JSON.stringify(body)
    }}).then(function(r){{
      if (r.ok) {{ window.location.href = '/admin/posts'; }}
      else {{ return r.json().then(function(j){{ alert(j.error || '保存失败'); }}); }}
    }});
  }});
}})();
</script>
</body></html>"#,
        id = post.id,
        title = title,
        slug = slug,
        publish = opt("publish"),
        draft = opt("draft"),
        pending = opt("pending"),
        future = opt("future"),
        scheduled_local = html_escape(&scheduled_local),
        category_boxes = category_boxes,
        tag_boxes = tag_boxes,
    )
}

/// 派生修订版本序号：修订列表按修改时间倒序（最新在前），`desc_index` 为倒序位置，
/// 返回从旧到新递增的序号（最早修订为 1，最新修订为 `total`）。一期不落库，纯展示派生。
fn revision_sequence(desc_index: usize, total: usize) -> usize {
    total - desc_index
}

/// 渲染一侧的差异行块：当前版本侧（left）保留共有行与删除片段，修订快照侧（right）保留共有行与新增片段。
/// 词内片段以 `<del>` / `<ins>` 标注；行级背景沿用 `diff-removed` / `diff-added`。
fn render_diff_block(lines: &[util::RichLine], side: &str) -> String {
    let mut rows = Vec::new();
    for line in lines {
        let keep = match line.tag {
            util::DiffTag::Same => true,
            util::DiffTag::Removed => side == "left",
            util::DiffTag::Added => side == "right",
        };
        if !keep {
            continue;
        }
        let class = match line.tag {
            util::DiffTag::Same => "diff-same",
            util::DiffTag::Removed => "diff-removed",
            util::DiffTag::Added => "diff-added",
        };
        let html: String = line
            .segments
            .iter()
            .filter_map(|seg| {
                let show = match seg.tag {
                    util::InlineTag::Same => true,
                    util::InlineTag::Removed => side == "left",
                    util::InlineTag::Added => side == "right",
                };
                if !show {
                    return None;
                }
                let text = html_escape(&seg.text);
                Some(match seg.tag {
                    util::InlineTag::Same => text,
                    util::InlineTag::Removed => {
                        format!(r#"<del class="diff-removed">{text}</del>"#)
                    }
                    util::InlineTag::Added => format!(r#"<ins class="diff-added">{text}</ins>"#),
                })
            })
            .collect();
        rows.push(format!(
            r#"<div class="diff-line {class}">{html}</div>"#,
            class = class,
            html = html,
        ));
    }
    rows.join("\n")
}

fn render_admin_revision_compare(
    main: &PostRow,
    revision: &PostRow,
    main_author: &str,
    rev_author: &str,
    rev_seq: usize,
    offset_minutes: i32,
) -> String {
    let title_diff = util::diff_lines_inline(&main.title, &revision.title);
    let excerpt_diff = util::diff_lines_inline(&main.excerpt, &revision.excerpt);
    let content_diff = util::diff_lines_inline(&main.content, &revision.content);

    let main_title_diff = render_diff_block(&title_diff, "left");
    let rev_title_diff = render_diff_block(&title_diff, "right");
    let main_excerpt_diff = render_diff_block(&excerpt_diff, "left");
    let rev_excerpt_diff = render_diff_block(&excerpt_diff, "right");
    let main_content_diff = render_diff_block(&content_diff, "left");
    let rev_content_diff = render_diff_block(&content_diff, "right");

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>修订对比</title>
<style>body{{max-width:900px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}.cols{{display:flex;gap:16px}}.col{{flex:1;border:1px solid #eee;border-radius:8px;padding:16px}}h2{{font-size:15px}}.meta{{color:#666;font-size:13px}}.diff-line{{white-space:pre-wrap;font-family:inherit;padding:1px 4px;border-radius:3px}}.diff-removed{{background:#fdecea;color:#a61b1b;text-decoration:line-through}}.diff-added{{background:#eaf6ec;color:#1e6b2e}}.diff-same{{color:#333}}del.diff-removed{{background:none;text-decoration:line-through;color:#a61b1b}}ins.diff-added{{background:none;color:#1e6b2e;text-decoration:none}}</style>
<body>
<h1>修订对比：{main_title}</h1>
<p><a href="/admin/posts/{main_id}/edit">返回编辑</a> · <a href="/admin/posts">文章列表</a></p>
<div class="cols">
  <div class="col">
    <h2>当前版本</h2>
    <div class="meta">作者：{main_author} · 状态：{main_status} · 修改于 {main_date}</div>
    <h3>{main_title_diff}</h3>
    <p><strong>摘要：</strong>{main_excerpt_diff}</p>
    <pre>{main_content_diff}</pre>
  </div>
  <div class="col">
    <h2>修订快照（第 {rev_seq} 版）</h2>
    <div class="meta">作者：{rev_author} · 状态：{rev_status} · 保存于 {rev_date}</div>
    <h3>{rev_title_diff}</h3>
    <p><strong>摘要：</strong>{rev_excerpt_diff}</p>
    <pre>{rev_content_diff}</pre>
    <form method="post" action="/admin/api/posts/{main_id}/revisions/{rev_id}/restore" style="margin-top:12px">
      <button type="submit" onclick="return confirm('确定还原到此版本？当前版本会先存入历史快照。')">还原此版本</button>
    </form>
  </div>
</div>
</body></html>"#,
        main_id = main.id,
        main_title = html_escape(&main.title),
        main_author = html_escape(main_author),
        main_status = html_escape(&main.status),
        main_date = html_escape(&date_fmt::to_local(&main.modified, offset_minutes)),
        main_title_diff = main_title_diff,
        main_excerpt_diff = main_excerpt_diff,
        main_content_diff = main_content_diff,
        rev_author = html_escape(rev_author),
        rev_status = html_escape(&revision.status),
        rev_date = html_escape(&date_fmt::to_local(&revision.modified, offset_minutes)),
        rev_seq = rev_seq,
        rev_id = revision.id,
        rev_title_diff = rev_title_diff,
        rev_excerpt_diff = rev_excerpt_diff,
        rev_content_diff = rev_content_diff,
    )
}

/// 文章编辑页（新建与编辑共用）：正文表单 + 封面选择器 + 修订历史 + 自定义字段区块。
///
/// 参数偏多但都是渲染所需的独立数据块（文章、术语、封面、修订、时区、自定义字段），
/// 拆结构体只会把同一份数据搬两次，故按仓库既有口径就地允许。
#[allow(clippy::too_many_arguments)]
fn render_admin_post_form(
    post: Option<&PostRow>,
    terms: Option<Vec<TermSummary>>,
    thumbnail: Option<&AttachmentSummary>,
    cover: &CoverPickerState,
    revisions: &[PostRow],
    revision_authors: &[String],
    offset_minutes: i32,
    custom_fields: &[(String, String)],
    password: &str,
    format: &str,
) -> String {
    let is_new = post.is_none();
    let id = post.map(|p| p.id).unwrap_or_default();
    let post_title = post.map(|p| p.title.as_str()).unwrap_or_default();
    let content = post.map(|p| p.content.as_str()).unwrap_or_default();
    let excerpt = post.map(|p| p.excerpt.as_str()).unwrap_or_default();
    let slug = post.map(|p| p.slug.as_str()).unwrap_or_default();
    let status = post.map(|p| p.status.as_str()).unwrap_or("draft");
    let post_type = post.map(|p| p.post_type.as_str()).unwrap_or("post");
    let comment_status = post.map(|p| p.comment_status.as_str()).unwrap_or("open");
    let term_ids = terms
        .unwrap_or_default()
        .iter()
        .map(|term| term.id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let thumbnail_value = thumbnail.map(|t| t.id.to_string()).unwrap_or_default();
    let thumbnail_id = thumbnail.map(|t| t.id);
    // 文章格式（G-21）：当前格式单选状态，`standard` 对应 WP 后台的 `value="0"`。
    let current_format = post_format::normalize(format);
    let mut format_radios = String::new();
    for (slug, label) in post_format::STRINGS {
        let value = if slug == post_format::STANDARD {
            "0"
        } else {
            slug
        };
        let checked = if current_format == slug {
            " checked"
        } else {
            ""
        };
        format_radios.push_str(&format!(
            r#"<label class="post-format-option"><input type="radio" name="format" value="{value}"{checked}> {label}</label>"#,
            label = html_escape(label),
            value = value,
            checked = checked,
        ));
    }
    // 定时时刻按站点本地时间回显（仅定时状态有值），空值表示未排期。
    let scheduled_local = match post {
        Some(row) if row.status == "future" => {
            site_time::utc_to_local_input(&row.date, offset_minutes)
        }
        _ => String::new(),
    };

    let thumbnail_url = thumbnail
        .filter(|t| !t.file_path.is_empty())
        .map(|t| format!("/wp-content/uploads/{}", t.file_path))
        .unwrap_or_default();
    let thumbnail_alt = thumbnail.map(|t| t.alt.as_str()).unwrap_or_default();
    let thumbnail_title = thumbnail.map(|t| t.title.as_str()).unwrap_or_default();

    let preview_html = match thumbnail {
        Some(_) => format!(
            r#"<img src="{thumb_url}" alt="{thumb_alt}"><span class="cover-title">{thumb_title}</span>"#,
            thumb_url = html_escape(&thumbnail_url),
            thumb_alt = html_escape(thumbnail_alt),
            thumb_title = html_escape(thumbnail_title),
        ),
        None => r#"<span class="cover-empty">暂无封面</span>"#.to_string(),
    };

    let page_path = if is_new {
        "/admin/posts/new".to_string()
    } else {
        format!("/admin/posts/{id}/edit")
    };

    let candidate_cards = cover
        .candidates
        .iter()
        .map(|candidate| {
            let active = Some(candidate.id) == thumbnail_id;
            let class = if active {
                "cover-candidate active"
            } else {
                "cover-candidate"
            };
            format!(
                r#"<button type="button" class="{class}" data-id="{cid}" data-url="{curl}" data-title="{ctitle}" data-alt="{calt}">
  <img src="{curl}" alt="{calt}">
  <span>{ctitle}</span>
</button>"#,
                class = class,
                cid = candidate.id,
                curl = html_escape(&candidate.url),
                ctitle = html_escape(&candidate.title),
                calt = html_escape(&candidate.alt),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let cover_keyword = html_escape(&cover.keyword);
    let cover_pagination =
        cover_pagination_links(&page_path, cover.page, cover.total_pages, &cover.keyword);
    let cover_clear_link = if cover.keyword.is_empty() {
        String::new()
    } else {
        format!(
            r#"<a href="{base}" class="cover-clear-filter">清除筛选</a>"#,
            base = html_escape(&page_path)
        )
    };

    let action = if is_new {
        "/admin/api/posts/new"
    } else {
        "/admin/api/posts/1/edit"
    };

    let revision_total = revisions.len();
    let revision_items = revisions
        .iter()
        .zip(revision_authors.iter())
        .enumerate()
        .map(|(index, (revision, author))| {
            let seq = revision_sequence(index, revision_total);
            let latest_badge = if index == 0 { " <span class=\"meta\">最新</span>" } else { "" };
            format!(
                r#"<li><a href="/admin/posts/{id}/revisions/{rid}">修订 {seq} · {rtitle}</a> <span class="meta">{author} · {rdate}</span>{badge}</li>"#,
                id = id,
                rid = revision.id,
                seq = seq,
                rtitle = html_escape(&revision.title),
                author = html_escape(author),
                rdate = html_escape(&date_fmt::to_local(&revision.modified, offset_minutes)),
                badge = latest_badge,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let revision_section = if is_new || revisions.is_empty() {
        String::new()
    } else {
        format!(
            r#"<fieldset class="cover-picker"><legend>修订历史（{count}）</legend><ul>{items}</ul></fieldset>"#,
            count = revisions.len(),
            items = revision_items,
        )
    };
    let custom_fields_section = render_custom_fields_section(id, is_new, custom_fields);
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>文章编辑</title>
<style>body{{max-width:760px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0}}input,textarea{{width:100%}}textarea{{min-height:160px}}button{{margin-top:16px}}.cover-picker{{margin:12px 0;border:1px solid #ddd;border-radius:8px;padding:12px}}.cover-preview{{display:flex;align-items:center;gap:8px;margin:8px 0;min-height:80px}}.cover-preview img{{max-width:96px;max-height:80px;border-radius:4px}}.cover-empty{{color:#888}}.cover-title{{font-size:13px}}.cover-actions{{margin:8px 0}}.cover-candidates{{display:flex;flex-wrap:wrap;gap:8px;margin-top:8px}}.cover-candidate{{border:2px solid #eee;background:#fff;border-radius:6px;padding:4px;cursor:pointer;margin:0}}.cover-candidate img{{max-width:72px;max-height:60px;display:block}}.cover-candidate span{{display:block;font-size:11px;color:#555;max-width:72px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}.cover-candidate.active{{border-color:#2563eb}}.cover-search{{display:flex;gap:8px;align-items:center;margin-bottom:8px}}.cover-search input{{flex:1;margin-top:0}}.cover-search button{{margin-top:0}}.cover-clear{{margin-left:8px}}.cover-clear-filter{{font-size:12px}}.cover-pagination{{margin-top:8px}}.cover-pagination a{{margin-right:12px}}.meta-table{{width:100%;border-collapse:collapse}}.meta-table td{{padding:4px 6px;vertical-align:middle;border-bottom:1px solid #f0f0f0}}.meta-table code{{font-size:12px;color:#555}}.meta-table form{{display:flex;gap:6px;margin:0}}.meta-table button{{margin:0}}.meta-add{{display:flex;gap:8px;align-items:center;margin-top:8px}}.meta-add input{{margin:0}}.meta-add button{{margin:0}}</style>
<body>
<h1>{title}</h1>
<p>最小后台骨架：当前保存标题、正文、摘要、slug、状态、类型、评论开关、关联分类标签与特色封面。</p>
<form id="post-form" data-action="{action}">
  <input type="hidden" name="id" value="{id}">
  <label>标题<input name="title" value="{post_title}"></label>
  <label>正文<textarea name="content">{content}</textarea></label>
  <label>摘要<input name="excerpt" value="{excerpt}"></label>
  <label>Slug<input name="slug" value="{slug}"></label>
  <label>状态<select name="status"><option value="publish" {publish}>已发布</option><option value="draft" {draft}>草稿</option><option value="pending" {pending}>待审</option><option value="future" {future}>定时</option></select></label>
  <label>定时发布时刻（站点本地时间）<input name="scheduled_at" type="datetime-local" step="60" value="{scheduled_local}"><small>仅状态为「定时」时生效；早于当前时刻会立即发布。</small></label>
  <label>类型<input name="post_type" value="{post_type}"></label>
  <label>评论开关<input name="comment_status" value="{comment_status}"></label>
  <fieldset class="post-format-picker"><legend>格式</legend>{format_radios}</fieldset>
  <label>关联分类/标签 ID（逗号分隔）<input name="terms" value="{term_ids}"></label>
  <label>查看口令<input name="password" value="{password}" autocomplete="off"><small>留空表示公开；填写后前台需输入该口令才能看正文（G-20，明文保存，后台可见）。</small></label>
  <fieldset class="cover-picker">
    <legend>特色封面</legend>
    <input type="hidden" name="thumbnail_id" id="thumbnail-id" value="{thumbnail_value}">
    <div id="cover-preview" class="cover-preview">{preview_html}</div>
    <p class="cover-actions">
      <button type="button" id="cover-clear" class="cover-clear">移除封面</button>
      <small>选中附件即挂接；填 0 表示解绑；留空表示不改动既有封面。</small>
    </p>
  </fieldset>
  <button type="submit">保存</button>
</form>
{revision_section}
{custom_fields_section}
<fieldset class="cover-picker">
  <form method="get" action="{page_path}" class="cover-search">
    <input type="text" name="q" value="{cover_keyword}" placeholder="搜索封面图片">
    <button type="submit">搜索</button>
    {cover_clear_link}
  </form>
  <div id="cover-candidates" class="cover-candidates">
{candidate_cards}
  </div>
  {cover_pagination}
</fieldset>
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
<script>
(function(){{
  var idInput=document.getElementById('thumbnail-id');
  var preview=document.getElementById('cover-preview');
  var cards=Array.prototype.slice.call(document.querySelectorAll('.cover-candidate'));
  function clearPreview(){{preview.innerHTML='<span class="cover-empty">暂无封面</span>';}}
  cards.forEach(function(card){{
    card.addEventListener('click',function(){{
      idInput.value=card.dataset.id;
      preview.innerHTML='<img src="'+card.dataset.url+'" alt="'+card.dataset.alt+'"><span class="cover-title">'+card.dataset.title+'</span>';
      cards.forEach(function(c){{c.classList.remove('active');}});
      card.classList.add('active');
    }});
  }});
  var clearBtn=document.getElementById('cover-clear');
  if(clearBtn){{clearBtn.addEventListener('click',function(){{
    idInput.value='0';clearPreview();
    cards.forEach(function(c){{c.classList.remove('active');}});
  }});}}
  var form=document.getElementById('post-form');
  if(form){{form.addEventListener('submit',function(e){{
    e.preventDefault();
    var data=new FormData(form);
    var terms=(data.get('terms')||'').split(/[,，\s]+/).filter(function(v){{return v.length>0;}}).map(Number);
    var thumb=data.get('thumbnail_id');
    var body={{
      title:data.get('title')||'',
      content:data.get('content')||'',
      excerpt:data.get('excerpt')||'',
      slug:data.get('slug')||'',
      status:data.get('status')||'draft',
      post_type:data.get('post_type')||'post',
      comment_status:data.get('comment_status')||'open',
      terms:terms,
      format:data.get('format')||'0',
      scheduled_at:data.get('scheduled_at')||null,
      password:data.get('password')||''
    }};
    if(thumb!==null && thumb!==''){{body.thumbnail_id=Number(thumb);}}
    if(body.status==='future'&&!body.scheduled_at){{alert('状态为「定时」时必须填写发布日期');return;}}
    fetch(form.dataset.action,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(body)}})
      .then(function(r){{
        if(r.ok){{window.location.href='/admin/posts';}}
        else{{return r.json().then(function(j){{alert(j.error||'保存失败');}});}}
      }});
  }});}}
}})();
</script>
</body></html>"#,
        title = if is_new {
            "新建文章"
        } else {
            "编辑文章"
        },
        action = action,
        id = id,
        post_title = html_escape(post_title),
        content = content,
        excerpt = html_escape(excerpt),
        slug = html_escape(slug),
        post_type = html_escape(post_type),
        comment_status = html_escape(comment_status),
        term_ids = html_escape(&term_ids),
        format_radios = format_radios,
        thumbnail_value = html_escape(&thumbnail_value),
        preview_html = preview_html,
        candidate_cards = candidate_cards,
        page_path = html_escape(&page_path),
        cover_keyword = cover_keyword,
        cover_clear_link = cover_clear_link,
        revision_section = revision_section,
        custom_fields_section = custom_fields_section,
        cover_pagination = cover_pagination,
        publish = selected(status == "publish"),
        draft = selected(status == "draft"),
        pending = selected(status == "pending"),
        future = selected(status == "future"),
        scheduled_local = html_escape(&scheduled_local),
        password = html_escape(password),
    )
}

/// 过滤出可编辑的自定义字段（Q22）：`_` 前缀内部键不展示、不可编辑，只由代码维护。
fn visible_custom_fields(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    pairs
        .into_iter()
        .filter(|(key, _)| !util::is_protected_meta_key(key))
        .collect()
}

/// 文章编辑页的「自定义字段」区块（G-19 / Q22）：列出非 `_` 前缀键，支持逐行改值、删除与新增。
///
/// 每个字段行都是独立表单（不与正文表单嵌套）；新建文章尚未落库，只给提示，保存后再添加。
fn render_custom_fields_section(
    id: i64,
    is_new: bool,
    custom_fields: &[(String, String)],
) -> String {
    if is_new {
        return r#"<fieldset class="cover-picker"><legend>自定义字段</legend><p>保存文章后可添加自定义字段。</p></fieldset>"#
            .to_string();
    }
    let action = html_escape(&format!("/admin/api/posts/{id}/meta"));
    let rows = custom_fields
        .iter()
        .map(|(key, value)| {
            format!(
                r#"  <tr><td><code>{key}</code></td><td><form method="post" action="{action}"><input type="hidden" name="action" value="update"><input type="hidden" name="meta_key" value="{key}"><input name="meta_value" value="{value}"><button type="submit">保存</button></form></td><td><form method="post" action="{action}" onsubmit="return confirm('删除该字段？')"><input type="hidden" name="action" value="delete"><input type="hidden" name="meta_key" value="{key}"><button type="submit">删除</button></form></td></tr>"#,
                key = html_escape(key),
                value = html_escape(value),
                action = action,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let table = if custom_fields.is_empty() {
        r#"  <tr><td colspan="3"><small>暂无自定义字段。</small></td></tr>"#.to_string()
    } else {
        rows
    };
    format!(
        r#"<fieldset class="cover-picker" id="custom-fields">
  <legend>自定义字段（{count}）</legend>
  <table class="meta-table"><tbody>
{table}
  </tbody></table>
  <form method="post" action="{action}" class="meta-add">
    <input type="hidden" name="action" value="add">
    <input name="meta_key" placeholder="字段名">
    <input name="meta_value" placeholder="值">
    <button type="submit">添加字段</button>
  </form>
  <small>以下划线 <code>_</code> 开头的字段为内部字段，不在此列表展示，也不可编辑（WP <code>is_protected_meta()</code> 口径）。</small>
</fieldset>"#,
        count = custom_fields.len(),
        table = table,
        action = action,
    )
}

fn selected(matched: bool) -> &'static str {
    if matched { "selected" } else { "" }
}

fn not_found_html(message: &str) -> Response {
    let body = format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>404</title><body><h1>404</h1><p>{}</p><p><a href="/">返回文章列表</a></p></body></html>"#,
        html_escape(message)
    );
    (StatusCode::NOT_FOUND, Html(body)).into_response()
}

fn bad_request_html(message: &str) -> Response {
    let body = format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>400</title><body><h1>400</h1><p>{}</p><p><a href="/admin/posts">返回文章列表</a></p></body></html>"#,
        html_escape(message)
    );
    (StatusCode::BAD_REQUEST, Html(body)).into_response()
}

fn not_found_json(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

fn internal_error(err: anyhow::Error) -> Response {
    // 详细错误只写入日志，前台统一返回通用文案；避免泄露 SQL、堆栈、连接串或凭据。
    error!(error = %err, "internal error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": "服务器读取数据失败" })),
    )
        .into_response()
}

/// 仓库层错误到 HTTP 响应的集中映射。响应文案沿用既有口径，不新增错误码字段。
fn repo_error_response(err: RepoError) -> Response {
    match err {
        RepoError::Internal(inner) => internal_error(inner),
        RepoError::NotFound(message) => not_found_json(&message),
        RepoError::Conflict(message) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        RepoError::InvalidInput(message) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::AdminUserFilter;

    /// 后台分页参数对齐 WP：请求认 `paged`，`page` 退为兼容别名。
    #[test]
    fn admin_pagination_query_accepts_wp_paged_and_legacy_page() {
        let posts: AdminPostQuery = serde_json::from_str(r#"{"paged":3}"#).expect("paged 可解析");
        assert_eq!(posts.page, Some(3));
        let legacy: AdminPostQuery =
            serde_json::from_str(r#"{"page":2}"#).expect("page 作为兼容别名仍可解析");
        assert_eq!(legacy.page, Some(2));
        let users: AdminUserQuery =
            serde_json::from_str(r#"{"paged":4}"#).expect("用户列表认 paged");
        assert_eq!(users.page, Some(4));
        let comments: CommentQuery =
            serde_json::from_str(r#"{"paged":5,"status":"pending"}"#).expect("评论列表认 paged");
        assert_eq!(comments.page, Some(5));
    }

    /// 后台越界页：WP `set_pagination_args()` 的 302 回末页，筛选条件随行。
    #[test]
    fn admin_page_overflow_redirects_to_last_page_with_filters() {
        assert!(admin_page_overflow_redirect("/admin/posts", 1, 1, "").is_none());
        assert!(
            admin_page_overflow_redirect("/admin/comments", 3, 0, "").is_none(),
            "零条数据不跳转"
        );
        let response = admin_page_overflow_redirect("/admin/posts", 5, 2, "&status=draft")
            .expect("越界应跳转");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/admin/posts?paged=2&status=draft"
        );
    }

    /// 前台越界页 404 口径：对齐 WP `handle_404()` 的「paged 且无文章 → 404」。
    #[test]
    fn paged_out_of_range_follows_wp_handle_404() {
        let payload =
            |page: i64, total: i64| serde_json::json!({ "page": page, "total_pages": total });
        assert!(!paged_out_of_range(&payload(1, 0)), "首屏空结果仍 200");
        assert!(!paged_out_of_range(&payload(2, 2)));
        assert!(paged_out_of_range(&payload(3, 2)), "越界页 404");
        assert!(
            paged_out_of_range(&payload(2, 0)),
            "零结果也不能翻到第 2 页"
        );
    }

    /// 后台分页链接统一带 `paged`，不再输出 WP 后台不认的 `page`。
    #[test]
    fn admin_pagination_links_use_paged_parameter() {
        let posts = post_pagination_links("/admin/posts", 2, 3, "&status=draft");
        assert!(posts.contains("?paged=1&status=draft"));
        assert!(posts.contains("?paged=3&status=draft"));
        let comments = comment_pagination_links("/admin/comments", 2, 3, Some("pending"));
        assert!(comments.contains("?paged=1&status=pending"));
        let media = util::render_pagination(2, 3, "旅行", "/admin/media", "q");
        assert!(media.contains("?paged=1&q="));
    }

    /// 单分类术语样本，供 `post_url` 的 `%category%` 段断言使用。
    fn category_terms() -> Vec<TermSummary> {
        vec![TermSummary {
            id: 2,
            name: "新闻".to_string(),
            slug: "news".to_string(),
            taxonomy: "category".to_string(),
            description: String::new(),
            parent_id: 0,
            count: 1,
        }]
    }

    fn record(id: i64, mime: &str, file: &str, title: &str) -> AttachmentRecord {
        AttachmentRecord {
            id,
            title: title.to_string(),
            slug: "slug".to_string(),
            mime_type: mime.to_string(),
            parent_id: 0,
            file_path: file.to_string(),
            alt: "替代文本".to_string(),
            date: String::new(),
            metadata: String::new(),
        }
    }

    #[test]
    fn cover_candidates_include_only_images() {
        let records = vec![
            record(1, "image/png", "2026/01/a.png", "封面 A"),
            record(2, "application/pdf", "2026/01/b.pdf", "文档 B"),
            record(3, "image/jpeg", "2026/01/c.jpg", "封面 C"),
        ];
        let candidates = build_cover_candidates(&records);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].id, 1);
        assert_eq!(candidates[0].url, "/wp-content/uploads/2026/01/a.png");
        assert_eq!(candidates[1].id, 3);
    }

    #[test]
    fn cover_candidate_url_empty_when_no_file() {
        let records = vec![record(1, "image/png", "", "无文件附件")];
        let candidates = build_cover_candidates(&records);
        assert_eq!(candidates[0].url, "");
    }

    #[test]
    fn revision_sequence_counts_oldest_to_newest_descending() {
        // 列表按修改时间倒序（索引 0 最新）；序号从旧到新递增，最早为 1、最新为 total。
        assert_eq!(revision_sequence(0, 3), 3);
        assert_eq!(revision_sequence(1, 3), 2);
        assert_eq!(revision_sequence(2, 3), 1);
        assert_eq!(revision_sequence(0, 1), 1);
    }

    fn term_row(id: i64, name: &str, taxonomy: &str, parent_id: i64) -> TermSummary {
        TermSummary {
            id,
            name: name.to_string(),
            slug: name.to_string(),
            taxonomy: taxonomy.to_string(),
            description: String::new(),
            parent_id,
            count: 0,
        }
    }

    fn post_row(id: i64, title: &str, modified: &str) -> PostRow {
        PostRow {
            id,
            author_id: 0,
            date: String::new(),
            title: title.to_string(),
            excerpt: String::new(),
            slug: String::new(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: modified.to_string(),
            content: String::new(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        }
    }

    #[test]
    fn dashboard_summary_counts_and_caps_recent_lists() {
        let posts: Vec<PostRow> = (0..6)
            .map(|i| post_row(i, &format!("文章{i}"), "2026-01-01"))
            .collect();
        let pages: Vec<PostRow> = (0..2)
            .map(|i| post_row(i, &format!("页面{i}"), "2026-01-01"))
            .collect();
        let comments: Vec<CommentSummary> = (0..6)
            .map(|i| CommentSummary {
                id: i,
                post_id: 0,
                post_title: "标题".to_string(),
                author: "作者".to_string(),
                date: String::new(),
                content: format!("评论{i}"),
                approved: "1".to_string(),
                comment_type: "comment".to_string(),
            })
            .collect();
        let attachments: Vec<AttachmentRecord> = (0..6)
            .map(|i| record(i, "image/png", "", &format!("附件{i}")))
            .collect();

        let summary = build_dashboard_summary(&posts, &pages, &comments, &attachments, 6, 2, 3, 4);

        assert_eq!(summary.post_count, 6);
        assert_eq!(summary.page_count, 2);
        assert_eq!(summary.comment_count, 3);
        assert_eq!(summary.attachment_count, 4);
        assert_eq!(summary.recent_posts.len(), 5);
        assert_eq!(summary.recent_comments.len(), 5);
        assert_eq!(summary.recent_attachments.len(), 5);
        // 截断后保留入参顺序，取前 5 条。
        assert_eq!(summary.recent_posts[0].id, 0);
        assert_eq!(summary.recent_comments[4].id, 4);
        assert_eq!(summary.recent_attachments[4].id, 4);
    }

    #[test]
    fn dashboard_summary_empty_sources_yield_zero_counts() {
        let summary = build_dashboard_summary(&[], &[], &[], &[], 0, 0, 0, 0);
        assert_eq!(summary.post_count, 0);
        assert_eq!(summary.page_count, 0);
        assert!(summary.recent_posts.is_empty());
        assert!(summary.recent_comments.is_empty());
        assert!(summary.recent_attachments.is_empty());
    }

    #[test]
    fn quick_edit_preserves_existing_fields_and_overrides_editable() {
        let existing = PostRow {
            id: 7,
            author_id: 3,
            date: "2026-01-01 10:00:00".to_string(),
            title: "旧标题".to_string(),
            excerpt: "摘要".to_string(),
            slug: "old-slug".to_string(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 2,
            modified: "2026-01-01 10:00:00".to_string(),
            content: "正文保留".to_string(),
            comment_status: "closed".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        let input = QuickEditRequest {
            title: "  新标题  ".to_string(),
            slug: "new-slug".to_string(),
            status: "draft".to_string(),
            terms: vec![2],
            scheduled_at: None,
        };
        let req = build_post_write_from_quick(&existing, &input);

        assert_eq!(req.title, "新标题");
        assert_eq!(req.slug, "new-slug");
        assert_eq!(req.status, "draft");
        assert_eq!(req.terms, vec![2]);
        // 既有字段保留，不改写正文 / 摘要 / 封面 / 归属。
        assert_eq!(req.content, "正文保留");
        assert_eq!(req.excerpt, "摘要");
        assert_eq!(req.author_id, Some(3));
        assert_eq!(req.comment_status, "closed");
        assert_eq!(req.parent_id, Some(0));
        assert_eq!(req.thumbnail_id, None);
    }

    #[test]
    fn truncate_chars_appends_ellipsis_only_when_longer() {
        assert_eq!(truncate_chars("短文本", 10), "短文本");
        assert_eq!(
            truncate_chars("一二三四五六七八九十十一", 6),
            "一二三四五六…"
        );
    }

    #[test]
    fn term_tree_nests_category_children_and_keeps_tags_flat() {
        let terms = vec![
            term_row(3, "标签", "post_tag", 0),
            term_row(2, "子分类", "category", 1),
            term_row(1, "父分类", "category", 0),
            term_row(4, "另一根分类", "category", 0),
        ];
        let tree = build_term_tree(&terms);
        let order: Vec<(i32, i64)> = tree.iter().map(|(d, t)| (*d, t.id)).collect();
        // 根分类按名称排序：另一根分类 → 父分类；父分类的子分类紧随其后；标签最后扁平。
        assert_eq!(order, vec![(0, 4), (0, 1), (1, 2), (0, 3),]);
    }

    #[test]
    fn cover_pagination_links_keep_keyword_and_page() {
        let html = cover_pagination_links("/admin/posts/1/edit", 2, 4, "旅行");
        assert!(html.contains("上一页"));
        assert!(html.contains("下一页"));
        assert!(html.contains("?paged=1&q="));
        assert!(html.contains("?paged=3&q="));
    }

    #[test]
    fn cover_pagination_links_empty_on_single_page() {
        assert_eq!(cover_pagination_links("/admin/posts/new", 1, 1, "x"), "");
    }

    #[test]
    fn custom_meta_key_validation_follows_wp_protected_prefix() {
        assert!(util::is_protected_meta_key("_thumbnail_id"));
        assert!(!util::is_protected_meta_key("seo_title"));
        assert_eq!(
            util::validate_custom_meta_key("  seo_title  "),
            Ok("seo_title".to_string())
        );
        assert_eq!(util::validate_custom_meta_key(""), Err("字段名不能为空"));
        assert_eq!(util::validate_custom_meta_key("   "), Err("字段名不能为空"));
        assert_eq!(
            util::validate_custom_meta_key("_internal"),
            Err("以下划线开头的字段为内部字段，不可编辑")
        );
        assert_eq!(
            util::validate_custom_meta_key("a b"),
            Err("字段名不能包含空白字符")
        );
        assert!(util::validate_custom_meta_key(&"k".repeat(191)).is_ok());
        assert!(util::validate_custom_meta_key(&"k".repeat(192)).is_err());
    }

    #[test]
    fn custom_fields_section_renders_rows_and_add_form_but_not_protected() {
        let fields = visible_custom_fields(vec![
            ("seo_title".to_string(), "前端 <b>标题</b>".to_string()),
            ("_thumbnail_id".to_string(), "7".to_string()),
        ]);
        assert_eq!(fields.len(), 1, "内部键不应进入可编辑列表");
        let html = render_custom_fields_section(7, false, &fields);
        assert!(html.contains("自定义字段（1）"));
        assert!(html.contains(r#"name="meta_key" value="seo_title""#));
        assert!(html.contains(r#"value="前端 &lt;b&gt;标题&lt;/b&gt;""#));
        assert!(html.contains(r#"action="/admin/api/posts/7/meta""#));
        assert!(html.contains(r#"name="action" value="delete""#));
        assert!(html.contains(r#"placeholder="字段名""#));
        assert!(!html.contains("_thumbnail_id"));
        assert!(html.contains("is_protected_meta()"));
    }

    #[test]
    fn custom_fields_section_asks_to_save_first_on_new_post() {
        let html = render_custom_fields_section(0, true, &[]);
        assert!(html.contains("保存文章后可添加自定义字段"));
        assert!(!html.contains("meta-add"));
    }

    #[test]
    fn post_form_renders_cover_search_with_keyword() {
        let cover = CoverPickerState {
            candidates: Vec::new(),
            keyword: "旅行".to_string(),
            page: 1,
            total_pages: 1,
        };
        let html = render_admin_post_form(
            None,
            None,
            None,
            &cover,
            &[],
            &[],
            480,
            &[],
            "",
            post_format::STANDARD,
        );
        assert!(html.contains("name=\"q\""));
        assert!(html.contains("value=\"旅行\""));
        assert!(html.contains("清除筛选"));
    }

    #[test]
    fn post_editor_offers_future_status_and_local_schedule_input() {
        let cover = CoverPickerState {
            candidates: Vec::new(),
            keyword: String::new(),
            page: 1,
            total_pages: 1,
        };
        let html = render_admin_post_form(
            None,
            None,
            None,
            &cover,
            &[],
            &[],
            480,
            &[],
            "",
            post_format::STANDARD,
        );
        assert!(
            html.contains("<option value=\"future\" "),
            "新建页应有「定时」状态"
        );
        assert!(
            html.contains("name=\"scheduled_at\"") && html.contains("type=\"datetime-local\""),
            "新建页应有本地时间输入框"
        );
        assert!(html.contains("data-action=\"/admin/api/posts/new\""));
        assert!(
            html.contains("scheduled_at:data.get('scheduled_at')"),
            "编辑器应经 JSON 提交 scheduled_at"
        );
    }

    #[test]
    fn post_editor_renders_plaintext_password_field() {
        let cover = CoverPickerState {
            candidates: Vec::new(),
            keyword: String::new(),
            page: 1,
            total_pages: 1,
        };
        let html = render_admin_post_form(
            None,
            None,
            None,
            &cover,
            &[],
            &[],
            480,
            &[],
            "秘密口令",
            post_format::STANDARD,
        );
        assert!(
            html.contains("name=\"password\" value=\"秘密口令\""),
            "后台应能看见并可修改当前口令（Q23 明文口径）"
        );
        assert!(
            html.contains("password:data.get('password')"),
            "编辑器应经 JSON 提交 password"
        );
    }

    #[test]
    fn post_editor_renders_post_format_radios() {
        let cover = CoverPickerState {
            candidates: Vec::new(),
            keyword: String::new(),
            page: 1,
            total_pages: 1,
        };
        let html =
            render_admin_post_form(None, None, None, &cover, &[], &[], 480, &[], "", "aside");
        // 十项单选：标准用 `0`，九种格式用 slug（对齐 WP `post_format_meta_box()` 的取值形态）。
        assert!(
            html.contains("name=\"format\" value=\"0\""),
            "应有标准格式单选"
        );
        for slug in post_format::SLUGS {
            assert!(
                html.contains(&format!("name=\"format\" value=\"{slug}\"")),
                "应列出格式 {slug}"
            );
        }
        assert!(
            html.contains("value=\"aside\" checked"),
            "当前格式应回显为选中态"
        );
        assert!(
            html.contains("format:data.get('format')"),
            "编辑器应经 JSON 提交 format"
        );
    }

    #[test]
    fn detail_page_marks_post_format_class_and_label() {
        let options = SiteOptions {
            home: "http://localhost:8080".to_string(),
            ..SiteOptions::default()
        };
        let mut detail = sample_detail();
        detail.password_required = false;
        let standard_html = render_detail(&options, &detail, false, None, 480);
        assert!(
            standard_html.contains(r#"<article class="post format-standard">"#),
            "无格式文章应带 format-standard（对齐 get_post_class()）"
        );
        assert!(!standard_html.contains("格式："), "标准格式不额外显示标签");

        detail.format = "quote".to_string();
        let quote_html = render_detail(&options, &detail, false, None, 480);
        assert!(quote_html.contains(r#"<article class="post format-quote">"#));
        assert!(
            quote_html.contains("格式：引语"),
            "非标准格式应显示中文标签"
        );
    }

    fn sample_detail() -> PostDetail {
        PostDetail {
            id: 77,
            title: "受保护样本".to_string(),
            content: "不可外泄的正文".to_string(),
            excerpt: "不可外泄的摘要".to_string(),
            author: "站长".to_string(),
            date: "2027-01-02 10:00:00".to_string(),
            date_gmt: "2027-01-02 02:00:00".to_string(),
            modified: "2027-01-02 10:00:00".to_string(),
            modified_gmt: "2027-01-02 02:00:00".to_string(),
            slug: "protected-sample".to_string(),
            comment_status: "open".to_string(),
            terms: Vec::new(),
            comments: Vec::new(),
            comment_page: 1,
            comment_total_pages: 1,
            thumbnail: None,
            thumbnail_srcset: None,
            thumbnail_sizes: None,
            url: "http://localhost:8080/2027/01/02/protected-sample/".to_string(),
            password_required: false,
            format: post_format::STANDARD.to_string(),
        }
    }

    #[test]
    fn password_gate_renders_form_and_hides_content() {
        let options = SiteOptions {
            home: "http://localhost:8080".to_string(),
            ..SiteOptions::default()
        };
        let detail = sample_detail();
        let html = render_password_gate(&options, &detail, false);
        assert!(html.contains("受保护：受保护样本"));
        assert!(html.contains("action=\"/postpass\""));
        assert!(html.contains("name=\"post_id\" value=\"77\""));
        assert!(html.contains("name=\"post_password\""));
        assert!(html.contains("此内容受密码保护"));
        assert!(
            !html.contains("不可外泄的正文") && !html.contains("不可外泄的摘要"),
            "口令页不得泄漏受保护正文与摘要"
        );
        assert!(!html.contains("密码不正确"), "首次展示不报错");

        let failed = render_password_gate(&options, &detail, true);
        assert!(failed.contains("密码不正确"));
    }

    #[test]
    fn postpass_redirect_path_strips_site_home() {
        assert_eq!(
            postpass_redirect_path(
                "http://localhost:8080",
                "http://localhost:8080/2027/01/02/protected-sample/"
            ),
            "/2027/01/02/protected-sample/"
        );
        assert_eq!(
            postpass_redirect_path("http://localhost:8080/", "/p/1/"),
            "/p/1/"
        );
        // 外站绝对地址收敛成站内路径，避免开放重定向。
        assert_eq!(
            postpass_redirect_path("http://localhost:8080", "https://evil.example/x"),
            "/https://evil.example/x"
        );
    }

    #[test]
    fn password_length_is_capped_at_form_limit() {
        assert!(post_password_invalid(&None).is_none());
        assert!(post_password_invalid(&Some(String::new())).is_none());
        assert!(post_password_invalid(&Some("x".repeat(255))).is_none());
        assert!(post_password_invalid(&Some("x".repeat(256))).is_some());
    }

    #[test]
    fn quick_edit_echoes_future_schedule_in_site_local_time() {
        let post = PostRow {
            id: 42,
            author_id: 1,
            // 入库为 UTC；站点 +8 时应回显为同日 17:30。
            date: "2999-12-31 09:30:00".to_string(),
            title: "定时样本".to_string(),
            excerpt: String::new(),
            slug: "scheduled-sample".to_string(),
            status: "future".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: "2027-01-02 00:00:00".to_string(),
            content: "正文".to_string(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        let html = render_admin_post_quick_edit_form(&post, &[], &[], 480);
        assert!(html.contains("<option value=\"future\" selected>"));
        assert!(
            html.contains("value=\"2999-12-31T17:30\""),
            "定时时刻应按站点本地时间回显"
        );

        let draft = PostRow {
            status: "draft".to_string(),
            ..post
        };
        let draft_html = render_admin_post_quick_edit_form(&draft, &[], &[], 480);
        assert!(
            draft_html
                .contains("name=\"scheduled_at\" type=\"datetime-local\" step=\"60\" value=\"\""),
            "非定时状态不应回显定时时刻"
        );
    }

    #[test]
    fn admin_and_front_lists_show_site_local_time() {
        let post = PostRow {
            id: 7,
            author_id: 1,
            date: "2027-01-01 20:00:00".to_string(),
            title: "跨日样本".to_string(),
            excerpt: String::new(),
            slug: "cross-day-sample".to_string(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: "2027-01-01 20:00:00".to_string(),
            content: "正文".to_string(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        // 入库 UTC 20:00，站点 +8 应展示次日 04:00。
        let filter = AdminPostFilter {
            post_type: "post".to_string(),
            ..Default::default()
        };
        let admin = render_admin_post_list(
            &filter,
            std::slice::from_ref(&post),
            &[],
            &[],
            &[],
            1,
            1,
            1,
            "",
            480,
            true,
        );
        assert!(
            admin.contains("2027-01-02 04:00:00"),
            "后台列表应展示站点本地时间"
        );
        let admin_utc = render_admin_post_list(
            &filter,
            std::slice::from_ref(&post),
            &[],
            &[],
            &[],
            1,
            1,
            1,
            "",
            0,
            true,
        );
        assert!(
            admin_utc.contains("2027-01-01 20:00:00"),
            "偏移为 0 时应展示入库原值"
        );
        assert_eq!(
            date_fmt::to_local("2027-01-01 20:00:00", 480),
            "2027-01-02 04:00:00"
        );
    }

    #[test]
    fn list_item_carries_local_date_and_gmt_original() {
        let options = SiteOptions {
            gmt_offset: 8.0,
            ..Default::default()
        };
        let post = PostRow {
            id: 11,
            author_id: 1,
            date: "2027-01-01 20:00:00".to_string(),
            title: "API 时区样本".to_string(),
            excerpt: String::new(),
            slug: "api-tz-sample".to_string(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: "2027-01-01 20:00:00".to_string(),
            content: "正文".to_string(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        let item = to_list_item(
            &options,
            &post,
            "作者".to_string(),
            "duke",
            Vec::new(),
            post_format::STANDARD.to_string(),
            None,
        );
        assert_eq!(item.date, "2027-01-02 04:00:00", "date 应是站点本地时间");
        assert_eq!(
            item.date_gmt, "2027-01-01 20:00:00",
            "date_gmt 应是库内 UTC 原值"
        );
        assert_eq!(item.modified, "2027-01-02 04:00:00");
        assert_eq!(item.modified_gmt, "2027-01-01 20:00:00");

        // 站点偏移为 0 时两者一致。
        let utc_options = SiteOptions {
            gmt_offset: 0.0,
            ..Default::default()
        };
        let utc_item = to_list_item(
            &utc_options,
            &post,
            "作者".to_string(),
            "duke",
            Vec::new(),
            post_format::STANDARD.to_string(),
            None,
        );
        assert_eq!(utc_item.date, utc_item.date_gmt);
    }

    #[test]
    fn post_url_uses_site_local_date_segment() {
        let options = SiteOptions {
            home: "http://localhost".to_string(),
            permalink_structure: "/%year%/%monthnum%/%day%/%postname%/".to_string(),
            gmt_offset: 8.0,
            ..Default::default()
        };
        let post = PostRow {
            id: 12,
            author_id: 1,
            // UTC 20:00 在 +8 站点是次日 04:00，链接日期段应跟本地日期走。
            date: "2027-01-01 20:00:00".to_string(),
            title: "链接时区样本".to_string(),
            excerpt: String::new(),
            slug: "permalink-tz-sample".to_string(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: "2027-01-01 20:00:00".to_string(),
            content: "正文".to_string(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        assert_eq!(
            post_url(&options, &post, &category_terms(), "duke"),
            "http://localhost/2027/1/2/permalink-tz-sample/",
            "日期段应使用站点本地日期（月/日不补零）"
        );

        let utc_options = SiteOptions {
            gmt_offset: 0.0,
            ..options.clone()
        };
        assert_eq!(
            post_url(&utc_options, &post, &category_terms(), "duke"),
            "http://localhost/2027/1/1/permalink-tz-sample/"
        );
        // 生成后的链接能被同一套结构解析回 slug，保证日期型结构可访问。
        assert_eq!(
            util::permalink_slug_from_segments(
                &options.permalink_structure,
                &["2027", "1", "2", "permalink-tz-sample"]
            ),
            Some("permalink-tz-sample".to_string())
        );
    }

    #[test]
    fn post_url_expands_category_and_author_tags() {
        let options = SiteOptions {
            home: "http://localhost".to_string(),
            permalink_structure: "/%year%/%category%/%author%/%postname%/".to_string(),
            gmt_offset: 8.0,
            ..Default::default()
        };
        let post = PostRow {
            id: 13,
            author_id: 1,
            date: "2027-01-01 20:00:00".to_string(),
            title: "分类作者链接样本".to_string(),
            excerpt: String::new(),
            slug: "term-permalink-sample".to_string(),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            comment_count: 0,
            modified: "2027-01-01 20:00:00".to_string(),
            content: "正文".to_string(),
            comment_status: "open".to_string(),
            parent_id: 0,
            menu_order: 0,
            mime_type: String::new(),
        };
        let terms = vec![
            TermSummary {
                id: 3,
                name: "技术".to_string(),
                slug: "tech".to_string(),
                taxonomy: "post_tag".to_string(),
                description: String::new(),
                parent_id: 0,
                count: 1,
            },
            TermSummary {
                id: 2,
                name: "新闻".to_string(),
                slug: "news".to_string(),
                taxonomy: "category".to_string(),
                description: String::new(),
                parent_id: 0,
                count: 1,
            },
        ];
        // 主分类取 terms 里第一个 category 项，作者段取 user_nicename。
        assert_eq!(primary_category_slug(&terms), "news");
        let item = to_list_item(
            &options,
            &post,
            "作者".to_string(),
            "duke",
            terms,
            post_format::STANDARD.to_string(),
            None,
        );
        assert_eq!(
            item.url,
            "http://localhost/2027/news/duke/term-permalink-sample/"
        );
        // 同一套结构能把生成的链接解析回 slug（四段路由 /{a}/{b}/{c}/{d} 负责）。
        assert_eq!(
            util::permalink_slug_from_segments(
                &options.permalink_structure,
                &["2027", "news", "duke", "term-permalink-sample"]
            ),
            Some("term-permalink-sample".to_string())
        );
    }

    #[test]
    fn comment_pagination_links_keep_status_and_page() {
        let html = comment_pagination_links("/admin/comments", 2, 4, Some("pending"));
        assert!(html.contains("上一页"));
        assert!(html.contains("下一页"));
        assert!(html.contains("?paged=1&status=pending"));
        assert!(html.contains("?paged=3&status=pending"));
    }

    #[test]
    fn comment_pagination_links_empty_on_single_page() {
        assert_eq!(comment_pagination_links("/admin/comments", 1, 1, None), "");
    }

    #[test]
    fn front_comment_pagination_preserves_article_context() {
        let html = comment_front_pagination("/posts/hello-wordpress-rust", 2, 3, true);
        assert!(html.contains("?comment_page=1"));
        assert!(html.contains("?comment_page=3"));
        assert!(html.contains("comment=awaiting"));
    }

    #[test]
    fn front_comment_pagination_empty_on_single_page() {
        assert_eq!(comment_front_pagination("/posts/x", 1, 1, false), "");
    }

    #[test]
    fn comment_status_filter_maps_spam_and_trash() {
        assert_eq!(comment_approved_filter(Some("spam")), Some("spam"));
        assert_eq!(comment_approved_filter(Some("trash")), Some("trash"));
        assert_eq!(comment_approved_filter(Some("approved")), Some("1"));
        assert_eq!(comment_approved_filter(Some("pending")), Some("0"));
        assert_eq!(comment_approved_filter(Some("all")), None);
    }

    #[test]
    fn comment_badge_labels_spam_and_trash() {
        assert!(comment_status_badge("spam").contains("垃圾"));
        assert!(comment_status_badge("trash").contains("回收站"));
        assert!(comment_status_badge("1").contains("已审"));
        assert!(comment_status_badge("0").contains("待审"));
    }

    #[test]
    fn comment_list_renders_badges_and_post_title() {
        let records = vec![
            CommentSummary {
                id: 1,
                post_id: 1,
                post_title: "示例文章".to_string(),
                author: "读者甲".to_string(),
                date: "2026-01-01 10:00:00".to_string(),
                content: "第一条留言".to_string(),
                approved: "1".to_string(),
                comment_type: "comment".to_string(),
            },
            CommentSummary {
                id: 2,
                post_id: 1,
                post_title: "示例文章".to_string(),
                author: "读者乙".to_string(),
                date: "2026-01-02 10:00:00".to_string(),
                content: "第二条留言".to_string(),
                approved: "0".to_string(),
                comment_type: "comment".to_string(),
            },
        ];
        let html = render_admin_comment_list(&records, None, Some("all"), 1, 1, 0);
        assert!(html.contains("已审"));
        assert!(html.contains("待审"));
        assert!(html.contains("示例文章"));
        assert!(html.contains("读者甲"));
        assert!(html.contains("第一条留言"));
    }

    #[test]
    fn comment_list_renders_edit_and_delete_actions() {
        let records = vec![CommentSummary {
            id: 7,
            post_id: 1,
            post_title: "示例文章".to_string(),
            author: "读者甲".to_string(),
            date: "2026-01-01 10:00:00".to_string(),
            content: "第一条留言".to_string(),
            approved: "1".to_string(),
            comment_type: "comment".to_string(),
        }];
        let html = render_admin_comment_list(&records, None, Some("all"), 1, 1, 0);
        assert!(html.contains("/admin/comments/7/edit"));
        assert!(html.contains("/admin/api/comments/7/delete"));
        assert!(html.contains("编辑"));
        assert!(html.contains("删除"));
    }

    #[test]
    fn comment_list_renders_trash_and_untrash_actions() {
        // D-4：非垃圾箱状态给「移入垃圾箱」，垃圾箱状态给「还原」（还原为待审）。
        let active = vec![CommentSummary {
            id: 8,
            post_id: 1,
            post_title: "示例文章".to_string(),
            author: "读者甲".to_string(),
            date: "2026-01-01 10:00:00".to_string(),
            content: "第一条留言".to_string(),
            approved: "1".to_string(),
            comment_type: "comment".to_string(),
        }];
        let html = render_admin_comment_list(&active, None, Some("all"), 1, 1, 0);
        assert!(html.contains(r#"action="/admin/api/comments/8/trash""#));
        assert!(html.contains("移入垃圾箱"));
        assert!(!html.contains(r#"action="/admin/api/comments/8/untrash""#));

        let trashed = vec![CommentSummary {
            id: 9,
            post_id: 1,
            post_title: "示例文章".to_string(),
            author: "读者乙".to_string(),
            date: "2026-01-02 10:00:00".to_string(),
            content: "第二条留言".to_string(),
            approved: "trash".to_string(),
            comment_type: "comment".to_string(),
        }];
        let html = render_admin_comment_list(&trashed, None, Some("trash"), 1, 1, 0);
        assert!(html.contains(r#"action="/admin/api/comments/9/untrash""#));
        assert!(html.contains("还原"));
        assert!(!html.contains(r#"action="/admin/api/comments/9/trash""#));
        assert!(html.contains("回收站"), "垃圾箱条目应显示回收站徽章");
    }

    #[test]
    fn comment_edit_form_renders_author_and_content() {
        let comment = CommentSummary {
            id: 7,
            post_id: 1,
            post_title: "示例文章".to_string(),
            author: "读者甲".to_string(),
            date: "2026-01-01 10:00:00".to_string(),
            content: "第一条留言".to_string(),
            approved: "1".to_string(),
            comment_type: "comment".to_string(),
        };
        let html = render_admin_comment_edit_form(&comment);
        assert!(html.contains("name=\"author\""));
        assert!(html.contains("name=\"content\""));
        assert!(html.contains("读者甲"));
        assert!(html.contains("第一条留言"));
        assert!(html.contains("/admin/api/comments/7/edit"));
    }

    #[test]
    fn posts_page_guard_only_matches_configured_id_when_front_is_static_page() {
        let posts_mode = SiteOptions {
            show_on_front: "posts".to_string(),
            page_for_posts: 5,
            ..Default::default()
        };
        assert!(!is_posts_page(&posts_mode, 5), "文章列表模式下不拦截页面");

        let static_page = SiteOptions {
            show_on_front: "page".to_string(),
            page_for_posts: 5,
            ..Default::default()
        };
        assert!(
            is_posts_page(&static_page, 5),
            "静态首页模式下命中文章页 ID 应渲染列表"
        );
        assert!(!is_posts_page(&static_page, 6), "其他页面 ID 不拦截");

        let unset = SiteOptions {
            show_on_front: "page".to_string(),
            page_for_posts: 0,
            ..Default::default()
        };
        assert!(!is_posts_page(&unset, 5), "未配置文章页时不拦截");
    }

    #[test]
    fn comment_node_renders_avatar_only_when_show_avatars_enabled() {
        let comment = models::CommentRow {
            id: 1,
            post_id: 1,
            author: "读者甲".to_string(),
            date: "2026-01-01 10:00:00".to_string(),
            content: "留言".to_string(),
            approved: "1".to_string(),
            comment_type: "comment".to_string(),
            parent_id: 0,
            email: "reader@example.test".to_string(),
        };
        let node = models::CommentNode {
            comment,
            children: vec![],
        };

        let enabled = SiteOptions {
            show_avatars: true,
            ..Default::default()
        };
        let html_on = render_comment_node(&node, &enabled, 1, 10, 0);
        assert!(html_on.contains("<img class=\"avatar\""));
        assert!(html_on.contains("gravatar.com/avatar/"));

        let disabled = SiteOptions {
            show_avatars: false,
            ..Default::default()
        };
        let html_off = render_comment_node(&node, &disabled, 1, 10, 0);
        assert!(!html_off.contains("<img class=\"avatar\""));
        assert!(!html_off.contains("gravatar.com"));
    }

    #[test]
    fn role_label_maps_known_roles_and_passes_unknown_through() {
        assert_eq!(role_label("administrator"), "管理员");
        assert_eq!(role_label("editor"), "编辑");
        assert_eq!(role_label("subscriber"), "订阅者");
        assert_eq!(role_label("unknown-role"), "unknown-role");
    }

    #[test]
    fn normalize_form_role_falls_back_to_subscriber() {
        assert_eq!(normalize_form_role(Some("author")), "author");
        assert_eq!(normalize_form_role(Some("  editor ")), "editor");
        assert_eq!(normalize_form_role(None), "subscriber");
        assert_eq!(normalize_form_role(Some("nope")), "subscriber");
    }

    #[test]
    fn valid_user_email_accepts_well_formed_and_rejects_bad() {
        assert!(valid_user_email("admin@example.test"));
        assert!(valid_user_email("  a.b@example.co  "));
        assert!(!valid_user_email("admin@localhost"));
        assert!(!valid_user_email("admin@"));
        assert!(!valid_user_email("@example.test"));
        assert!(!valid_user_email("admin example.test"));
        assert!(!valid_user_email(""));
    }

    #[test]
    fn user_form_new_renders_login_and_password_fields() {
        let html = render_admin_user_form(None);
        assert!(html.contains("name=\"user_login\""));
        assert!(html.contains("name=\"password\""));
        assert!(html.contains("/admin/api/users/new"));
        assert!(!html.contains("disabled"));
    }

    #[test]
    fn register_form_renders_public_fields() {
        let html = render_register_page(None);
        assert!(html.contains("name=\"user_login\""));
        assert!(html.contains("name=\"user_email\""));
        assert!(html.contains("name=\"password\""));
        assert!(html.contains("/api/register"));
    }

    #[test]
    fn register_form_renders_error_message() {
        let html = render_register_page(Some("邮箱格式不正确"));
        assert!(html.contains("邮箱格式不正确"));
    }

    #[test]
    fn forgot_form_renders_login_or_email_field() {
        let html = render_forgot_page(None);
        assert!(html.contains("name=\"login_or_email\""));
        assert!(html.contains("/api/forgot-password"));
    }

    #[test]
    fn reset_form_renders_hidden_token_and_password_fields() {
        let html = render_reset_page(Some("tok123"), None);
        assert!(html.contains("name=\"token\" value=\"tok123\""));
        assert!(html.contains("name=\"password\""));
        assert!(html.contains("name=\"password2\""));
        assert!(html.contains("/api/reset-password"));
    }

    #[test]
    fn reset_form_escapes_error_message() {
        let html = render_reset_page(None, Some("<script>x</script>"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn reset_token_validity_uses_strict_future_timestamp() {
        assert!(reset_token_is_valid(2000, 1000));
        assert!(!reset_token_is_valid(1000, 1000));
        assert!(!reset_token_is_valid(500, 1000));
    }

    #[test]
    fn reset_tokens_are_unique_and_long_enough() {
        let a = new_reset_token();
        let b = new_reset_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn user_form_edit_disables_login_and_keeps_password_optional() {
        let user = AdminUserView {
            id: 9,
            user_login: "editor_one".to_string(),
            user_email: "editor@example.test".to_string(),
            display_name: "编辑一号".to_string(),
            user_nicename: "editor-one".to_string(),
            roles: vec!["editor".to_string()],
            nickname: "编辑昵称".to_string(),
            first_name: "编辑".to_string(),
            last_name: "一号".to_string(),
            description: "简介".to_string(),
        };
        let html = render_admin_user_form(Some(&user));
        assert!(html.contains("/admin/api/users/9/edit"));
        assert!(html.contains("disabled"));
        assert!(html.contains("留空则不修改"));
        assert!(html.contains("editor@example.test"));
        assert!(html.contains("编辑一号"));
    }

    #[test]
    fn user_list_renders_rows_and_role_labels() {
        let users = vec![AdminUserView {
            id: 3,
            user_login: "author_two".to_string(),
            user_email: "author@example.test".to_string(),
            display_name: "作者二".to_string(),
            user_nicename: "author-two".to_string(),
            roles: vec!["author".to_string()],
            nickname: String::new(),
            first_name: String::new(),
            last_name: String::new(),
            description: String::new(),
        }];
        let filter = AdminUserFilter::default();
        let html = render_admin_user_list(&users, &filter, &users, 1, 1, 1, "");
        assert!(html.contains("/admin/users/3/edit"));
        assert!(html.contains("author@example.test"));
        assert!(html.contains("作者"));
        assert!(html.contains(r#"name="q""#), "用户列表需带关键词搜索框");
        assert!(
            html.contains(r#"value="administrator""#),
            "需带角色筛选下拉"
        );
    }

    #[test]
    fn settings_privacy_page_is_select_with_pages_and_current_selection() {
        let pages = vec![
            post_row(1, "隐私政策页", "2026-01-01"),
            post_row(2, "关于本站", "2026-01-01"),
        ];

        let unset = SiteOptions {
            page_for_privacy_policy: 0,
            ..Default::default()
        };
        let html_unset = render_settings_page(&unset, &pages);
        assert!(html_unset.contains(r#"<select name="page_for_privacy_policy">"#));
        assert!(html_unset.contains(r#"<option value="0" selected>未设置</option>"#));
        assert!(html_unset.contains("隐私政策页（ID 1）"));
        assert!(html_unset.contains("关于本站（ID 2）"));

        let selected = SiteOptions {
            page_for_privacy_policy: 2,
            ..Default::default()
        };
        let html_selected = render_settings_page(&selected, &pages);
        assert!(html_selected.contains(r#"<option value="2" selected>关于本站（ID 2）</option>"#));
        assert!(!html_selected.contains(r#"<option value="1" selected>"#));
    }
    #[test]
    fn rfc822_date_formats_known_stamps() {
        assert_eq!(
            rfc822_date("2027-01-02 10:00:00"),
            "Sat, 02 Jan 2027 10:00:00 +0000"
        );
        assert_eq!(
            rfc822_date("2026-12-31 23:59:59"),
            "Thu, 31 Dec 2026 23:59:59 +0000"
        );
        // 解析失败时原样返回，不 panic。
        assert_eq!(rfc822_date("bad"), "bad");
        assert_eq!(rfc822_date(""), "");
    }

    #[test]
    fn render_article_feed_emits_rss_with_items() {
        let options = SiteOptions {
            title: "示例站点".to_string(),
            tagline: "一句话描述".to_string(),
            home: "http://127.0.0.1:8080/".to_string(),
            site_url: "http://127.0.0.1:8080".to_string(),
            ..Default::default()
        };
        let payload = serde_json::json!({
            "posts": [
                {
                    "title": "含 <标签> 的标题",
                    "url": "http://127.0.0.1:8080/hello",
                    "date_gmt": "2027-01-02 10:00:00",
                    "excerpt": "摘要 & 说明"
                }
            ]
        });
        let xml = render_article_feed(&options, &payload, 10);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(xml.contains("<rss version=\"2.0\">"));
        assert!(xml.contains("<title>示例站点</title>"));
        assert!(xml.contains("<link>http://127.0.0.1:8080</link>"));
        assert!(xml.contains("含 &lt;标签&gt; 的标题"));
        assert!(xml.contains("<pubDate>Sat, 02 Jan 2027 10:00:00 +0000</pubDate>"));
        assert!(xml.contains("摘要 &amp; 说明"));
    }

    #[test]
    fn render_article_feed_caps_item_count() {
        let options = SiteOptions::default();
        let posts: Vec<serde_json::Value> = (0..5)
            .map(|index| {
                serde_json::json!({
                    "title": format!("文章 {index}"),
                    "url": format!("/p{index}"),
                    "date_gmt": "2027-01-02 10:00:00",
                    "excerpt": ""
                })
            })
            .collect();
        let payload = serde_json::json!({ "posts": posts });
        let xml = render_article_feed(&options, &payload, 2);
        assert_eq!(xml.matches("<item>").count(), 2);
    }

    #[test]
    fn form_field_value_reads_and_decodes_nonce() {
        let body = b"title=hello&_wpnonce=0123456789abcdef&next=%E4%B8%AD";
        assert_eq!(
            form_field_value(body, CSRF_FORM_FIELD),
            Some("0123456789abcdef".to_string())
        );
        assert_eq!(form_field_value(body, "next"), Some("中".to_string()));
        assert_eq!(form_field_value(body, "missing"), None);
        // `+` 在表单体里代表空格；百分号非法时按字面量保留。
        assert_eq!(
            form_field_value(b"_wpnonce=a+b%zz", CSRF_FORM_FIELD),
            Some("a b%zz".to_string())
        );
    }

    #[test]
    fn csrf_token_matches_requires_exact_value() {
        assert!(csrf_token_matches("abc123", Some("abc123")));
        assert!(csrf_token_matches("abc123", Some(" abc123 ")));
        assert!(!csrf_token_matches("abc123", None));
        assert!(!csrf_token_matches("abc123", Some("")));
        assert!(!csrf_token_matches("abc123", Some("abc124")));
        assert!(!csrf_token_matches("abc123", Some("abc1234")));
    }

    #[test]
    fn inject_csrf_script_places_token_before_body_end() {
        let html =
            "<html><body><form method=\"post\" action=\"/admin/api/posts\"></form></body></html>";
        let patched = inject_csrf_script(html, "nonce42");
        assert!(patched.contains(r#"var WP_NONCE="nonce42";"#));
        assert!(
            patched.ends_with("</body></html>"),
            "脚本应插在 </body> 之前"
        );
        assert!(
            patched.find("WP_NONCE").expect("含令牌") < patched.find("</body>").expect("含尾标签")
        );
        // 没有 </body> 的响应原样返回，避免拼接出坏结构。
        assert_eq!(
            inject_csrf_script("<div>片段</div>", "nonce42"),
            "<div>片段</div>"
        );
    }

    #[test]
    fn csrf_script_covers_forms_and_fetch() {
        let script = csrf_script("nonce42");
        assert!(script.contains("querySelectorAll('form')"));
        assert!(script.contains("_wpnonce"));
        assert!(script.contains("X-WP-Nonce"));
        assert!(script.contains("window.fetch"));
    }

    #[test]
    fn admin_post_query_normalizes_filters_and_keeps_them_in_pagination() {
        let query = AdminPostQuery {
            post_type: None,
            status: Some("all".to_string()),
            page: Some(3),
            q: Some(" 关键词 ".to_string()),
            author: Some(2),
            category: Some(7),
            after: Some("2027-01-01".to_string()),
            before: Some(String::new()),
        };
        let filter = query.to_filter();
        assert_eq!(filter.post_type, "post");
        assert_eq!(filter.status, None, "all 视为不过滤");
        assert_eq!(filter.keyword.as_deref(), Some("关键词"));
        assert_eq!(filter.before_date, None, "空日期视为不过滤");

        let suffix = query.pagination_suffix();
        assert!(suffix.contains("q=%E5%85%B3%E9%94%AE%E8%AF%8D"));
        assert!(suffix.contains("author=2"));
        assert!(suffix.contains("category=7"));
        assert!(suffix.contains("after=2027-01-01"));
        assert!(!suffix.contains("page="), "附加串不含 page");
        assert!(suffix.starts_with('&'));

        let plain = AdminPostQuery::default();
        assert_eq!(plain.pagination_suffix(), "");
        assert_eq!(plain.to_filter().post_type, "post");
    }

    #[test]
    fn admin_user_query_builds_filter_and_pagination_suffix() {
        let query = AdminUserQuery {
            q: Some(" admin ".to_string()),
            role: Some("editor".to_string()),
            page: Some(2),
        };
        let filter = query.to_filter();
        assert_eq!(filter.keyword.as_deref(), Some("admin"));
        assert_eq!(filter.role.as_deref(), Some("editor"));

        let suffix = query.pagination_suffix();
        assert_eq!(suffix, "&q=admin&role=editor");

        assert_eq!(AdminUserQuery::default().pagination_suffix(), "");
        assert!(!AdminUserQuery::default().to_filter().has_extra_conditions());
    }

    #[test]
    fn admin_post_bulk_form_renders_action_select_and_id_sink() {
        let filter = AdminPostFilter {
            post_type: "post".to_string(),
            ..Default::default()
        };
        let bulk = render_admin_post_bulk_actions(&filter, "&status=draft", true);
        assert!(bulk.contains(r#"action="/admin/api/posts/bulk""#));
        assert!(bulk.contains(r#"name="action""#));
        assert!(bulk.contains(r#"value="trash""#));
        assert!(bulk.contains("移入回收站"));
        assert!(bulk.contains(r#"value="restore""#));
        assert!(bulk.contains(r#"value="delete""#));
        assert!(bulk.contains(r#"id="bulk-ids""#));
        assert!(bulk.contains("status=draft"), "批量操作需带回列表筛选");
    }

    #[test]
    fn recycle_bin_disabled_switches_trash_to_permanent_delete() {
        // 对齐 WP `wp_trash_post()`：`EMPTY_TRASH_DAYS=0` 时回收站被禁用，移入即永久删除。
        assert!(recycle_bin_enabled(30));
        assert!(recycle_bin_enabled(1));
        assert!(!recycle_bin_enabled(0));
        assert!(!recycle_bin_enabled(-1));

        let filter = AdminPostFilter {
            post_type: "post".to_string(),
            ..Default::default()
        };
        let bulk_off = render_admin_post_bulk_actions(&filter, "", false);
        assert!(
            bulk_off.contains("永久删除（回收站已禁用）"),
            "禁用回收站时批量下拉需改文案"
        );
        assert!(
            !bulk_off.contains(">移入回收站</option>"),
            "禁用回收站时不应再出现「移入回收站」文案"
        );
    }

    #[test]
    fn admin_profile_form_shows_editable_fields_and_password_block() {
        let user = AdminUserView {
            id: 3,
            user_login: "editor01".to_string(),
            user_email: "editor01@example.test".to_string(),
            display_name: "编辑一号".to_string(),
            user_nicename: "editor01".to_string(),
            roles: vec!["editor".to_string()],
            nickname: "小编".to_string(),
            first_name: "编".to_string(),
            last_name: "辑".to_string(),
            description: "负责稿件".to_string(),
        };
        let html = render_admin_profile(&user, true);
        assert!(html.contains("资料已保存"));
        assert!(html.contains(r#"name="display_name""#));
        assert!(html.contains(r#"name="user_email""#));
        assert!(html.contains(r#"name="current_password""#));
        assert!(html.contains("编辑"), "应展示角色中文名");
        assert!(!html.contains(r#"name="role""#), "个人资料页不改角色");

        let quiet = render_admin_profile(&user, false);
        assert!(!quiet.contains("资料已保存"));
    }

    #[test]
    fn feed_alternate_link_declares_site_feed() {
        assert_eq!(
            feed_alternate_link("http://localhost:8080/", "示例站点"),
            r#"<link rel="alternate" type="application/rss+xml" title="示例站点 &raquo; Feed" href="http://localhost:8080/feed">"#
        );
        assert_eq!(
            feed_alternate_link("http://localhost:8080", ""),
            r#"<link rel="alternate" type="application/rss+xml" title="Feed" href="http://localhost:8080/feed">"#
        );
        assert_eq!(
            feed_alternate_link("", "Site"),
            r#"<link rel="alternate" type="application/rss+xml" title="Site &raquo; Feed" href="/feed">"#
        );
    }

    #[test]
    fn canonical_href_collapses_slashes_and_adds_trailing_slash() {
        let home = "http://localhost:8080/";
        assert_eq!(
            canonical_href(home, "/category//news/"),
            "http://localhost:8080/category/news/"
        );
        assert_eq!(canonical_href(home, "/"), "http://localhost:8080/");
        assert_eq!(
            canonical_href(home, "/hello-world"),
            "http://localhost:8080/hello-world/",
            "文章型路径补尾斜杠"
        );
        assert_eq!(
            canonical_href("http://localhost:8080", "/2027/01/02"),
            "http://localhost:8080/2027/01/02",
            "日期归档维持无尾斜杠形态"
        );
        assert_eq!(
            canonical_href("http://localhost:8080", "/sitemap.xml"),
            "http://localhost:8080/sitemap.xml",
            "文件型不加斜杠"
        );
        assert_eq!(
            canonical_href("http://localhost:8080", "/attachment/5"),
            "http://localhost:8080/attachment/5",
            "无带斜杠路由的端点不加斜杠"
        );
        assert_eq!(
            canonical_href("http://localhost:8080", "/feed"),
            "http://localhost:8080/feed",
            "feed 不加斜杠"
        );
        assert_eq!(
            canonical_href("", "/hello-world"),
            "/hello-world/",
            "home 为空时退化为纯路径"
        );
    }

    #[test]
    fn sitemap_renders_urlset_with_optional_lastmod() {
        let entries = vec![
            ("http://localhost:8080/".to_string(), String::new()),
            (
                "http://localhost:8080/?p=1&x=2".to_string(),
                "2027-01-02T03:04:05+08:00".to_string(),
            ),
        ];
        let xml = render_sitemap(&entries);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset"));
        assert!(xml.ends_with("</urlset>"));
        assert!(xml.contains("<loc>http://localhost:8080/</loc>"));
        assert!(xml.contains("&amp;"), "loc 需做 XML 转义");
        assert_eq!(xml.matches("<lastmod>").count(), 1, "空 lastmod 不输出标签");
        assert!(xml.contains("<lastmod>2027-01-02T03:04:05+08:00</lastmod>"));
    }

    #[test]
    fn w3c_date_carries_site_offset() {
        assert_eq!(
            w3c_date("2027-01-02 03:04:05", 480),
            "2027-01-02T03:04:05+08:00"
        );
        assert_eq!(
            w3c_date("2027-01-02 03:04:05", -300),
            "2027-01-02T03:04:05-05:00"
        );
        assert_eq!(w3c_date("", 0), "", "解析失败返回空串");
    }

    #[test]
    fn date_archive_canonical_path_zero_pads_month_and_day() {
        let year = util::date_archive_from_segments(&["2027"]).unwrap();
        assert_eq!(year.base_path(), "/2027");
        assert_eq!(year.canonical_path(), "/2027");
        let month = util::date_archive_from_segments(&["2027", "1"]).unwrap();
        assert_eq!(month.base_path(), "/2027/1");
        assert_eq!(month.canonical_path(), "/2027/01");
        let day = util::date_archive_from_segments(&["2027", "1", "2"]).unwrap();
        assert_eq!(day.base_path(), "/2027/1/2");
        assert_eq!(day.canonical_path(), "/2027/01/02");
    }

    #[test]
    fn paged_query_redirects_to_wp_path_form() {
        let query = ListQuery {
            page: None,
            paged: Some(2),
            search: None,
        };
        let response = paged_query_redirect("/category/tech", &query).expect("应跳转");
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("/category/tech/page/2/")
        );
        // 旧形态 `?page=N` 同样跳转，搜索词随行带过去。
        let legacy = ListQuery {
            page: Some(3),
            paged: None,
            search: Some("前端 博客".to_string()),
        };
        let response = paged_query_redirect("/", &legacy).expect("应跳转");
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert_eq!(
            location,
            format!("/page/3/?s={}", util::url_encode("前端 博客"))
        );
        // 第 1 页与不带参数等价，不做 301；`paged` 优先于 `page`。
        assert!(
            paged_query_redirect(
                "/",
                &ListQuery {
                    page: Some(1),
                    paged: None,
                    search: None,
                }
            )
            .is_none()
        );
        let both = ListQuery {
            page: Some(2),
            paged: Some(4),
            search: None,
        };
        let response = paged_query_redirect("/", &both).expect("应跳转");
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("/page/4/")
        );
    }
}
