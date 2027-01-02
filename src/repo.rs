use async_trait::async_trait;
use sqlx::Row;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use sqlx::sqlite::SqlitePool;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::config::AppConfig;
use crate::error::{RepoError, RepoResult};
use crate::migrations::{self, CURRENT_SCHEMA_VERSION};
use crate::models::{
    AdminCredential, AdminUserUpdate, AdminUserView, AttachmentRecord, AttachmentSummary,
    AttachmentUpdateRequest, AttachmentWriteRequest, Author, CommentNotifyTargets, CommentRow,
    CommentSummary, CommentVerdict, CommentWriteRequest, NewAdminUser, PostRow, PostWriteRequest,
    ResetToken, ResetUser, SettingsWriteRequest, SiteOptions, TermSummary, TermWriteRequest,
    resolve_author_display, serialize_capabilities, wp_capability_roles,
};
use crate::seed::load_seed;
use crate::site_time;

/// 从 usermeta 表名推导前缀，拼出 `wp_capabilities` 元键（多站点为 `{prefix}capabilities`）。
fn capabilities_meta_key(usermeta_table: &str) -> String {
    let prefix = usermeta_table.strip_suffix("usermeta").unwrap_or("wp_");
    format!("{prefix}capabilities")
}

/// 后台评论状态过滤子句；`approved` 接受 "1"/"0"/"spam"/"trash"，其余取值视为不过滤。
fn comment_approved_clause(approved: Option<&str>) -> &'static str {
    match approved {
        Some("1") => "AND c.comment_approved = '1'",
        Some("0") => "AND c.comment_approved = '0'",
        Some("spam") => "AND c.comment_approved = 'spam'",
        Some("trash") => "AND c.comment_approved = 'trash'",
        _ => "",
    }
}

/// 后台文章状态筛选子句；`None` 表示不过滤，`Some(_)` 以参数绑定状态值。
fn post_status_clause(status: Option<&str>) -> &'static str {
    match status {
        Some(_) => "AND post_status = ?",
        None => "",
    }
}

/// 后台用户列表筛选条件（对齐 WP `users.php?s=` / `role=`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdminUserFilter {
    /// 关键词：登录名 / 邮箱 / 显示名 LIKE。
    pub keyword: Option<String>,
    /// 角色名（如 `administrator`），按 `wp_capabilities` 元值匹配。
    pub role: Option<String>,
}

impl AdminUserFilter {
    /// 归一化：去空白关键词与空白角色，空值等价不过滤。
    pub fn normalized(mut self) -> Self {
        self.keyword = self
            .keyword
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.role = self
            .role
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self
    }

    pub fn has_extra_conditions(&self) -> bool {
        self.keyword.is_some() || self.role.is_some()
    }
}

/// 拼出后台用户列表的 `WHERE` 子句与绑定参数；列表与计数共用，保证口径一致。
///
/// 角色筛选走 `EXISTS (usermeta)`：PHP 序列化里角色名以 `"role";b:1` 形式出现，
/// 因此按 `%"role"%` 做 LIKE 匹配（与 `wp_capability_roles` 的解析口径一致）。
fn admin_user_filter_clause(
    users: &str,
    usermeta: &str,
    capabilities_key: &str,
    filter: &AdminUserFilter,
) -> (String, Vec<AdminFilterParam>) {
    let mut clause = String::from("WHERE 1 = 1");
    let mut params: Vec<AdminFilterParam> = Vec::new();
    if let Some(keyword) = filter.keyword.as_deref() {
        clause.push_str(
            " AND (user_login LIKE ? ESCAPE '!' OR user_email LIKE ? ESCAPE '!' OR display_name LIKE ? ESCAPE '!')",
        );
        let like = format!("%{}%", escape_like(keyword));
        params.push(AdminFilterParam::Text(like.clone()));
        params.push(AdminFilterParam::Text(like.clone()));
        params.push(AdminFilterParam::Text(like));
    }
    if let Some(role) = filter.role.as_deref() {
        clause.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM {usermeta} um WHERE um.user_id = {users}.ID AND um.meta_key = ? AND um.meta_value LIKE ? ESCAPE '!')"
        ));
        params.push(AdminFilterParam::Text(capabilities_key.to_string()));
        params.push(AdminFilterParam::Text(format!("%\"{role}\"%")));
    }
    (clause, params)
}

/// 后台文章列表筛选条件（对齐 WP `edit.php` 的 `s` / `author` / `cat` / `post_status` 组合）。
///
/// `status` 传 `Some("all")` 或 `None` 都表示不按状态过滤；关键词按标题 + 正文 LIKE 匹配，
/// 与前台搜索同一转义口径（见 [`escape_like`]）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdminPostFilter {
    pub post_type: String,
    pub status: Option<String>,
    pub keyword: Option<String>,
    pub author_id: Option<i64>,
    pub term_id: Option<i64>,
    /// `post_date` 下界（含），`YYYY-MM-DD` 或 `YYYY-MM-DD HH:MM:SS` 字符串按字面量比较。
    pub after_date: Option<String>,
    /// `post_date` 上界（含）。
    pub before_date: Option<String>,
}

impl AdminPostFilter {
    /// 归一化：去空白关键词、把 `all` 状态当不过滤。
    pub fn normalized(mut self) -> Self {
        self.status = self
            .status
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "all");
        self.keyword = self
            .keyword
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        self.after_date = self
            .after_date
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        self.before_date = self
            .before_date
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        self
    }

    /// 是否带了任何附加筛选（除类型之外），供 UI 判断是否显示「清除筛选」。
    pub fn has_extra_conditions(&self) -> bool {
        self.status.is_some()
            || self.keyword.is_some()
            || self.author_id.is_some()
            || self.term_id.is_some()
            || self.after_date.is_some()
            || self.before_date.is_some()
    }
}

/// 筛选子句的绑定参数；SQLite / MySQL 两侧按顺序 bind。
#[derive(Clone, Debug, PartialEq, Eq)]
enum AdminFilterParam {
    Text(String),
    Int(i64),
}

/// 拼出后台文章列表的 `WHERE` 子句与绑定参数；列表与计数共用同一份，保证口径一致。
fn admin_post_filter_clause(
    posts: &str,
    term_relationships: &str,
    filter: &AdminPostFilter,
) -> (String, Vec<AdminFilterParam>) {
    let mut clause = String::from("WHERE post_type = ?");
    let mut params = vec![AdminFilterParam::Text(filter.post_type.clone())];
    if let Some(status) = filter.status.as_deref() {
        clause.push_str(" AND post_status = ?");
        params.push(AdminFilterParam::Text(status.to_string()));
    }
    if let Some(keyword) = filter.keyword.as_deref() {
        clause.push_str(" AND (post_title LIKE ? ESCAPE '!' OR post_content LIKE ? ESCAPE '!')");
        let like = format!("%{}%", escape_like(keyword));
        params.push(AdminFilterParam::Text(like.clone()));
        params.push(AdminFilterParam::Text(like));
    }
    if let Some(author_id) = filter.author_id {
        clause.push_str(" AND post_author = ?");
        params.push(AdminFilterParam::Int(author_id));
    }
    if let Some(term_id) = filter.term_id {
        clause.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM {term_relationships} tr WHERE tr.object_id = {posts}.ID AND tr.term_taxonomy_id = ?)"
        ));
        params.push(AdminFilterParam::Int(term_id));
    }
    if let Some(after) = filter.after_date.as_deref() {
        clause.push_str(" AND post_date >= ?");
        params.push(AdminFilterParam::Text(after.to_string()));
    }
    if let Some(before) = filter.before_date.as_deref() {
        clause.push_str(" AND post_date <= ?");
        params.push(AdminFilterParam::Text(before.to_string()));
    }
    (clause, params)
}

/// 转义 LIKE 模式中的转义符、`%`、`_`，配合 SQL `ESCAPE '!'` 使关键词按字面量匹配，
/// 避免关键词里的通配符被解释为模式符号。转义符选用普通字符 `!`，规避 SQLite 对
/// 反斜杠字面量长度的校验差异。
fn escape_like(keyword: &str) -> String {
    keyword
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_")
}

/// 判断 SQLx 错误是否为「数据表不存在」；样例库可能尚未建 usermeta，按缺角色元数据回退。
fn is_unknown_table_error(err: &sqlx::Error) -> bool {
    let Some(db) = err.as_database_error() else {
        return false;
    };
    let message = db.message().to_lowercase();
    message.contains("doesn't exist")
        || message.contains("no such table")
        || message.contains("unknown table")
}

fn normalize_post_status(status: &str) -> String {
    match status {
        "publish" | "draft" | "pending" | "private" | "future" | "trash" => status.to_string(),
        _ => "draft".to_string(),
    }
}

/// 解析「定时发布」入参。
///
/// 返回 `Ok(None)` 表示调用方没有提交定时时刻（空串 / 缺省），`Ok(Some(utc))` 为换算后的
/// UTC 入库字符串；本地时间无法解析时报 `InvalidInput`。写侧据此决定 `post_date` 与是否
/// 因「时刻已过」把状态直接落为 `publish`。
fn resolve_scheduled_utc(
    scheduled_at: Option<&str>,
    offset_minutes: i32,
) -> Result<Option<String>, RepoError> {
    let Some(raw) = scheduled_at
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    match site_time::local_to_utc(raw, offset_minutes) {
        Some(utc) => Ok(Some(utc)),
        None => Err(RepoError::InvalidInput(
            "发布日期无法识别，请填写 2027-01-01 09:30 这样的站点本地时间".to_string(),
        )),
    }
}

/// 用户名原始行：显示名 / 登录名，用于组装显示名回退链。
#[derive(sqlx::FromRow)]
struct UserNameRow {
    id: i64,
    display_name: String,
    user_login: String,
    user_nicename: String,
}

/// 文章-术语关联原始行：批量取术语时带出 `post_id` 用于分组。
#[derive(sqlx::FromRow)]
struct TermForPostRow {
    post_id: i64,
    id: i64,
    name: String,
    slug: String,
    taxonomy: String,
    description: String,
    parent_id: i64,
    count: i64,
}

fn normalize_post_type(post_type: &str) -> String {
    match post_type {
        "post" | "page" => post_type.to_string(),
        _ => "post".to_string(),
    }
}

/// 当前时刻字符串，供到点发布 tick 与文章写入共用同一时钟基线。
pub fn now_datetime_string() -> String {
    chrono_now_string()
}

fn chrono_now_string() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let naive = chrono::DateTime::from_timestamp(secs as i64, 0).unwrap_or_default();
    naive.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// `days` 天前的 UTC 时刻字符串：回收站与垃圾评论清理的截止时间。
///
/// 与 `*_gmt` 列比较（库里 `*_gmt` 存 UTC），避免站点时区参与判定。
pub fn utc_datetime_days_ago(days: i64) -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or_default()
        .saturating_sub(days.max(0) * 86_400);
    chrono::DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn normalize_comment_order(value: &str) -> String {
    match value {
        "asc" | "desc" => value.to_string(),
        _ => "asc".to_string(),
    }
}

fn normalize_show_on_front(value: &str) -> String {
    match value {
        "posts" | "page" => value.to_string(),
        _ => "posts".to_string(),
    }
}

fn normalize_comment_status(value: &str) -> String {
    match value {
        "open" | "closed" => value.to_string(),
        _ => "open".to_string(),
    }
}

fn normalize_taxonomy(value: &str) -> String {
    match value {
        "category" | "post_tag" => value.to_string(),
        _ => "post_tag".to_string(),
    }
}

fn slugify(value: &str) -> String {
    crate::util::sanitize_slug(value)
}

fn normalize_base(value: &str, default: &str) -> String {
    let trimmed = value.trim().trim_matches('/');
    if trimmed.is_empty() {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

fn options_from_map(map: &HashMap<String, String>) -> SiteOptions {
    let get = |key: &str| map.get(key).cloned().unwrap_or_default();
    let posts_per_page = get("posts_per_page").parse::<i64>().unwrap_or(10);

    let home = get("home");
    let site_url = get("siteurl");
    let home = if home.is_empty() {
        site_url.clone()
    } else {
        home
    };
    let site_url = if site_url.is_empty() {
        home.clone()
    } else {
        site_url
    };
    let gmt_offset = get("gmt_offset").parse::<f64>().unwrap_or(0.0);
    let comments_per_page = get("comments_per_page").parse::<i64>().unwrap_or(50).max(1);
    let comment_order = get("comment_order");
    let thread_comments = get("thread_comments") == "1";
    let thread_comments_depth = get("thread_comments_depth")
        .parse::<i64>()
        .unwrap_or(5)
        .max(1);
    let show_on_front = get("show_on_front");
    let page_on_front = get("page_on_front").parse::<i64>().unwrap_or(0);
    let page_for_posts = get("page_for_posts").parse::<i64>().unwrap_or(0);
    let allowed_upload_mimes = normalize_upload_mimes(&get("upload_mimes"));
    let comment_moderation = get("comment_moderation") == "1";
    // WP `comment_previously_approved` 缺省开启；仅显式 "0" 视为关闭。
    let comment_previously_approved = get("comment_previously_approved") != "0";
    let moderation_keys = get("moderation_keys");
    let comment_max_links = get("comment_max_links").parse::<i64>().unwrap_or(0).max(0);
    let disallowed_keys = get("disallowed_keys");
    // WP 两个通知开关缺省开启；仅显式 "0" 视为关闭。
    let comments_notify = get("comments_notify") != "0";
    let moderation_notify = get("moderation_notify") != "0";
    // WP `show_avatars` 缺省开启；仅显式 "0" 视为关闭。
    let show_avatars = get("show_avatars") != "0";
    let avatar_default = crate::util::normalize_avatar_default(&get("avatar_default"));
    let admin_email = get("admin_email");
    let default_category = get("default_category").parse::<i64>().unwrap_or(1).max(0);
    let page_for_privacy_policy = get("wp_page_for_privacy_policy")
        .parse::<i64>()
        .unwrap_or(0)
        .max(0);
    let blog_public = get("blog_public") != "0";
    let default_comment_status = normalize_comment_status(&get("default_comment_status"));
    let thumbnail_size_w = get("thumbnail_size_w").parse::<i64>().unwrap_or(150).max(0);
    let thumbnail_size_h = get("thumbnail_size_h").parse::<i64>().unwrap_or(150).max(0);
    let medium_size_w = get("medium_size_w").parse::<i64>().unwrap_or(300).max(0);
    // WP `medium_size_h` / `large_size_h` 缺省 0＝不限高（等比缩放宽，G-28 对齐）。
    let medium_size_h = get("medium_size_h").parse::<i64>().unwrap_or(0).max(0);
    let large_size_w = get("large_size_w").parse::<i64>().unwrap_or(1024).max(0);
    let large_size_h = get("large_size_h").parse::<i64>().unwrap_or(0).max(0);

    SiteOptions {
        title: get("blogname"),
        tagline: get("blogdescription"),
        home,
        site_url,
        posts_per_page,
        permalink_structure: get("permalink_structure"),
        category_base: normalize_base(&get("category_base"), "category"),
        tag_base: normalize_base(&get("tag_base"), "tag"),
        timezone_string: get("timezone_string"),
        gmt_offset,
        date_format: if get("date_format").is_empty() {
            "F j, Y".to_string()
        } else {
            get("date_format")
        },
        time_format: if get("time_format").is_empty() {
            "g:i a".to_string()
        } else {
            get("time_format")
        },
        comments_per_page,
        comment_order: if comment_order.is_empty() {
            "asc".to_string()
        } else {
            comment_order
        },
        thread_comments,
        thread_comments_depth,
        show_on_front: if show_on_front.is_empty() {
            "posts".to_string()
        } else {
            show_on_front
        },
        page_on_front,
        page_for_posts,
        allowed_upload_mimes,
        comment_moderation,
        comment_previously_approved,
        moderation_keys,
        comment_max_links,
        disallowed_keys,
        comments_notify,
        moderation_notify,
        show_avatars,
        avatar_default,
        admin_email,
        default_category,
        page_for_privacy_policy,
        blog_public,
        default_comment_status,
        thumbnail_size_w,
        thumbnail_size_h,
        medium_size_w,
        medium_size_h,
        large_size_w,
        large_size_h,
    }
}

/// 规范化上传类型清单：按逗号/空白分隔、小写、去空去重；空值回退内置默认全集。
fn normalize_upload_mimes(raw: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let ext = token.trim().to_ascii_lowercase();
        if ext.is_empty() {
            continue;
        }
        if seen.insert(ext.clone()) {
            out.push(ext);
        }
    }
    if out.is_empty() {
        return crate::models::DEFAULT_ALLOWED_UPLOAD_MIMES.to_string();
    }
    out.join(",")
}

/// 解析逗号分隔的整数 ID 列表；去空、去重、保序。
fn parse_id_list(raw: &str) -> Vec<i64> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for token in raw.split(',') {
        let id = match token.trim().parse::<i64>() {
            Ok(id) if id > 0 => id,
            _ => continue,
        };
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

fn post_select_columns() -> &'static str {
    r#"
    ID AS id, post_author AS author_id, post_date AS date, post_title AS title,
    post_excerpt AS excerpt, post_name AS slug, post_status AS status, post_type,
    comment_count, post_modified AS modified, post_content AS content, comment_status,
    post_parent AS parent_id, menu_order, post_mime_type AS mime_type
    "#
}

/// MySQL/MariaDB 读取层专用列片段：主键与外键在真实 WP 库里为 `BIGINT UNSIGNED`，
/// sqlx 的 MySQL 驱动对 UNSIGNED 列不能解码成 `i64`，这里在 SQL 层 CAST 成有符号整数。
fn post_select_columns_mysql() -> &'static str {
    r#"
    CAST(ID AS SIGNED) AS id, CAST(post_author AS SIGNED) AS author_id,
    CAST(post_date AS CHAR) AS date, post_title AS title,
    post_excerpt AS excerpt, post_name AS slug, post_status AS status, post_type,
    comment_count, CAST(post_modified AS CHAR) AS modified, post_content AS content, comment_status,
    CAST(post_parent AS SIGNED) AS parent_id, menu_order, post_mime_type AS mime_type
    "#
}

#[cfg(test)]
pub mod repo_tests;

#[async_trait]
pub trait Repo: Send + Sync {
    async fn site_options(&self) -> RepoResult<SiteOptions>;
    async fn save_site_settings(&self, request: &SettingsWriteRequest) -> RepoResult<()>;
    async fn list_posts(&self, limit: i64, offset: i64) -> RepoResult<Vec<PostRow>>;
    async fn count_published_posts(&self) -> RepoResult<i64>;
    async fn get_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>>;
    async fn get_page_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>>;
    /// 列出可公开页面，按层级排序：父级升序、同级 `menu_order` 升序、再按 ID 升序。
    /// 父级缺失按顶层处理（`post_parent=0`），循环引用一期不检测。
    async fn list_pages(&self) -> RepoResult<Vec<PostRow>>;
    async fn author(&self, author_id: i64) -> RepoResult<Author>;
    /// 批量取作者：按用户 ID 集合返回 `id -> Author`；缺失作者按「未命名作者」回退，口径同 [`Self::author`]。
    async fn authors_by_ids(&self, author_ids: &[i64]) -> RepoResult<HashMap<i64, Author>>;
    async fn author_by_nicename(&self, nicename: &str) -> RepoResult<Option<Author>>;
    async fn admin_credentials_by_login(&self, login: &str) -> RepoResult<Option<AdminCredential>>;
    /// 读取用户 `wp_capabilities` 元键值（PHP 序列化数组）；缺表/缺键返回 `Ok(None)`。
    async fn user_capabilities_meta(&self, user_id: i64) -> RepoResult<Option<String>>;
    /// 读取用户昵称 / 名 / 姓元数据；usermeta 缺表时返回空映射，供显示名回退链使用。
    async fn author_display_meta(&self, user_id: i64) -> RepoResult<HashMap<String, String>>;
    async fn update_user_password_hash(&self, user_id: i64, password_hash: &str) -> RepoResult<()>;
    /// 写入单条用户元数据：存在则更新，缺失则插入（昵称 / 名 / 姓 / 简介等）。
    async fn upsert_user_meta(&self, user_id: i64, key: &str, value: &str) -> RepoResult<()>;
    /// 后台用户列表（只读视图，不含密码哈希）；角色取自 `wp_capabilities` 元键。
    async fn list_admin_users(&self) -> RepoResult<Vec<AdminUserView>>;
    /// 后台用户列表（分页 + 关键词 + 角色筛选），口径对齐 WP `users.php?s=` / `role=`。
    async fn list_users_filtered(
        &self,
        filter: &AdminUserFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AdminUserView>>;
    /// 后台用户列表筛选后的总数；与 [`Self::list_users_filtered`] 同一口径。
    async fn count_users_filtered(&self, filter: &AdminUserFilter) -> RepoResult<i64>;
    /// 删除用户并处理其内容归属：`reassign_to` 为接收者 ID 时转移文章作者，
    /// 为 `None` 时把 `post_author` 归零（内容保留、按「未命名作者」展示，不误删数据）。
    ///
    /// 用户不存在返回 NotFound；接收者不存在返回 InvalidInput。
    async fn delete_user(&self, user_id: i64, reassign_to: Option<i64>) -> RepoResult<()>;
    /// 判定登录名是否已被占用（新建时查重）。
    async fn admin_user_login_taken(&self, login: &str) -> RepoResult<bool>;
    /// 判定邮箱是否已被占用（新建 / 注册时查重）。
    async fn admin_user_email_taken(&self, email: &str) -> RepoResult<bool>;
    /// 新建后台用户并落库能力 / 昵称元数据，返回新用户 ID。
    async fn create_admin_user(&self, input: &NewAdminUser) -> RepoResult<i64>;
    /// 更新后台用户资料 / 角色 / 可选密码；用户不存在返回 `Ok(false)`。
    async fn update_admin_user(&self, id: i64, input: &AdminUserUpdate) -> RepoResult<bool>;
    /// 按登录名或邮箱查找找回密码命中用户；未命中返回 `Ok(None)`，不含口令哈希。
    async fn find_reset_user(&self, login_or_email: &str) -> RepoResult<Option<ResetUser>>;
    /// 落库一条一次性找回密码令牌，绑定用户与 Unix 秒过期时间戳。
    async fn create_reset_token(
        &self,
        user_id: i64,
        token: &str,
        expires_at: i64,
    ) -> RepoResult<()>;
    /// 按令牌读取记录；不存在返回 `Ok(None)`，不过滤过期（过期由调用方判定）。
    async fn take_reset_token(&self, token: &str) -> RepoResult<Option<ResetToken>>;
    /// 作废令牌（重置成功后删除）；令牌一次性，不可重复使用。
    async fn consume_reset_token(&self, token: &str) -> RepoResult<()>;
    async fn list_posts_by_author(
        &self,
        author_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    async fn count_posts_by_author(&self, author_id: i64) -> RepoResult<i64>;
    async fn search_posts(
        &self,
        keyword: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    /// 搜索结果总数；与 [`Self::search_posts`] 同一匹配口径（标题 / 摘要 / 正文 LIKE）。
    async fn count_search_posts(&self, keyword: &str) -> RepoResult<i64>;
    /// 按 `post_date`（站点本地时间字符串）闭区间取已发布文章，用于日期归档列表。
    async fn list_posts_by_date_range(
        &self,
        from: &str,
        to: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    /// 日期归档总数；与 [`Self::list_posts_by_date_range`] 同一区间口径。
    async fn count_posts_by_date_range(&self, from: &str, to: &str) -> RepoResult<i64>;
    /// 按 slug 取 `private` 文章，供已登录且有权者访问私密文章详情；前台列表 / 归档 / 搜索不走这里。
    async fn get_private_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>>;
    async fn post_distribution(&self) -> RepoResult<Vec<(String, i64)>>;
    async fn list_admin_posts(
        &self,
        post_type: &str,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    /// 后台文章列表总数；与 [`Self::list_admin_posts`] 同一类型 / 状态筛选口径。
    async fn count_admin_posts(&self, post_type: &str, status: Option<&str>) -> RepoResult<i64>;
    /// 后台文章列表（带关键词 / 作者 / 分类筛选）：与 [`Self::count_admin_posts_filtered`]
    /// 共用同一份 `WHERE` 口径，保证分页总数与当页条数一致。
    async fn list_admin_posts_filtered(
        &self,
        filter: &AdminPostFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    /// 后台文章列表筛选后的总数。
    async fn count_admin_posts_filtered(&self, filter: &AdminPostFilter) -> RepoResult<i64>;
    async fn get_post_by_id(&self, post_id: i64) -> RepoResult<Option<PostRow>>;
    async fn upsert_post(&self, request: &PostWriteRequest) -> RepoResult<i64>;
    async fn update_post(&self, post_id: i64, request: &PostWriteRequest) -> RepoResult<()>;
    /// 读取文章的查看口令（`wp_posts.post_password`，G-20）；空串表示文章不设口令，文章不存在也返回空串。
    async fn post_password(&self, post_id: i64) -> RepoResult<String>;
    /// 从给定文章 ID 中挑出「设了口令」的那些，供列表 / feed 隐藏摘要时避免逐条查询。
    async fn protected_post_ids(&self, ids: &[i64]) -> RepoResult<Vec<i64>>;
    /// 列出某主文章的修订快照（`post_type='revision'`），按修改时间 / ID 倒序。
    async fn list_revisions(&self, parent_id: i64) -> RepoResult<Vec<PostRow>>;
    /// 回滚修订快照：把快照全量内容（标题/摘要/正文/状态/评论开关/slug/作者/排序）复制回主文章；
    /// 还原前先把当前版本存为一条新修订快照（保留回退点），术语关联与特色封面保持当前版本不变。
    /// 主文章不存在返回 NotFound；快照不存在返回 NotFound；快照不属于当前文章返回 InvalidInput。
    async fn restore_revision(&self, post_id: i64, rev_id: i64) -> RepoResult<()>;
    async fn trash_post(&self, post_id: i64) -> RepoResult<()>;
    /// 回收站恢复：仅 `trash` 状态文章可恢复，回退为 `publish`；非回收站文章返回 InvalidInput，不存在返回 NotFound。
    async fn restore_post(&self, post_id: i64) -> RepoResult<()>;
    /// 读取粘性（置顶）文章 ID 列表（选项 `sticky_posts`，逗号分隔存储）。
    async fn sticky_post_ids(&self) -> RepoResult<Vec<i64>>;
    /// 置顶 / 取消置顶文章；不存在返回 NotFound。
    async fn set_sticky(&self, post_id: i64, sticky: bool) -> RepoResult<()>;
    async fn delete_post_permanently(&self, post_id: i64) -> RepoResult<()>;
    /// 回收站里超过 `days` 天仍未恢复的文章 ID（按 `post_modified_gmt` 判定，G-17）。
    async fn list_expired_trash_ids(&self, days: i64) -> RepoResult<Vec<i64>>;
    /// 删除超过 `days` 天的垃圾与垃圾箱评论（`comment_approved` 为 `spam` / `trash`），返回删除条数（G-17 / D-4）。
    async fn delete_expired_junk_comments(&self, days: i64) -> RepoResult<i64>;
    /// 到点自动发布：把 `post_type='post'`、`post_status='future'` 且 `post_date <= now` 的文章
    /// 转成 `publish`，返回本次转换条数。
    ///
    /// 口径对齐 WP `publish_future_post` / `wp_publish_post`：只改状态、保留 `post_date` 原定时时刻，
    /// 不动 `post_modified`（定时发布不是人工编辑）。`now` 取自 [`now_datetime_string`]，与文章写入
    /// 共用同一时钟基线；页面（`post_type='page'`）不参与自动发布。
    async fn publish_due_future_posts(&self, now: &str) -> RepoResult<u64>;
    async fn slug_exists(&self, post_type: &str, slug: &str, exclude_id: i64) -> RepoResult<bool>;

    /// 挂接/解绑文章特色封面（`_thumbnail_id` postmeta）。
    /// `None` 不动既有封面；`Some(0)` 解绑；`Some(n>0)` 须对应存在的 attachment 附件，否则报 InvalidInput。
    async fn set_thumbnail(&self, post_id: i64, thumbnail_id: Option<i64>) -> RepoResult<()>;

    /// 读取文章全部 postmeta（含 `_` 前缀内部键），按 `meta_key`、`meta_id` 排序。
    /// 展示层过滤（Q22：内部键不展示、不可编辑）由调用方负责，见 `util::is_protected_meta_key`。
    async fn list_post_meta(&self, post_id: i64) -> RepoResult<Vec<(String, String)>>;

    /// 对齐 WP `update_post_meta()`：键已存在则改该键第一条的值，否则插入一条。
    async fn set_post_meta(&self, post_id: i64, key: &str, value: &str) -> RepoResult<()>;

    /// 对齐 WP `delete_post_meta( $id, $key )`：删除该键的全部行。
    async fn delete_post_meta(&self, post_id: i64, key: &str) -> RepoResult<()>;

    /// 对齐 WP `wp_unique_post_slug`：基础 slug 被同类型其他文章占用时，按 -2、-3 递增编号。
    /// 优先采用提交 slug，为空则按标题生成；清洗后仍为空时兜底为 `post`。
    async fn unique_post_slug(
        &self,
        post_type: &str,
        preferred: &str,
        title: &str,
        exclude_id: i64,
    ) -> RepoResult<String> {
        let base = {
            let cleaned = if preferred.trim().is_empty() {
                slugify(title)
            } else {
                slugify(preferred)
            };
            if cleaned.is_empty() {
                "post".to_string()
            } else {
                cleaned
            }
        };
        let mut candidate = base.clone();
        let mut suffix = 2;
        loop {
            if !self.slug_exists(post_type, &candidate, exclude_id).await? {
                return Ok(candidate);
            }
            candidate = format!("{}-{}", base, suffix);
            suffix += 1;
        }
    }
    async fn list_admin_terms(&self, taxonomy: Option<&str>) -> RepoResult<Vec<TermSummary>>;
    async fn get_term_by_id(&self, term_id: i64) -> RepoResult<Option<TermSummary>>;
    async fn upsert_term(&self, request: &TermWriteRequest) -> RepoResult<i64>;
    async fn update_term(&self, term_id: i64, request: &TermWriteRequest) -> RepoResult<()>;
    async fn delete_term(&self, term_id: i64) -> RepoResult<()>;
    async fn terms_for_post(&self, post_id: i64) -> RepoResult<Vec<TermSummary>>;
    /// 批量取文章术语：按文章 ID 集合返回 `post_id -> 术语列表`，排序口径同 [`Self::terms_for_post`]。
    async fn terms_for_posts(&self, post_ids: &[i64])
    -> RepoResult<HashMap<i64, Vec<TermSummary>>>;
    /// 文章格式 slug（G-21）：读 `post_format` 分类法术语并去掉 `post-format-` 前缀；
    /// 没有格式返回 `Ok(None)`（对齐 `get_post_format()` 的 `false`）。
    async fn post_format(&self, post_id: i64) -> RepoResult<Option<String>>;
    /// 批量取文章格式：`post_id -> 格式 slug`，无格式的文章不出现在结果里。
    async fn post_formats(&self, post_ids: &[i64]) -> RepoResult<HashMap<i64, String>>;
    /// 写文章格式（对齐 `set_post_format()`）：空串 / `standard` 清空既有格式；
    /// 其余先按 slug 复用或建出 `post-format-{slug}` 术语，再替换该文章的格式关系。
    async fn set_post_format(&self, post_id: i64, format: &str) -> RepoResult<()>;
    async fn term_by_slug(&self, taxonomy: &str, slug: &str) -> RepoResult<Option<TermSummary>>;
    async fn list_posts_by_term(
        &self,
        term_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>>;
    async fn count_posts_by_term(&self, term_id: i64) -> RepoResult<i64>;
    /// 前台已批准普通评论；`order` 为 asc/desc，`limit`/`offset` 按顶级评论分页。
    async fn comments_for_post(
        &self,
        post_id: i64,
        order: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentRow>>;
    /// 前台该文章已批准普通评论总数（不计入待审/spam/trash），用于评论分页。
    async fn count_public_comments(&self, post_id: i64) -> RepoResult<i64>;
    /// 新建评论；`verdict` 为审核判定结果，仅已批准评论计入文章 `comment_count`。
    async fn create_comment(
        &self,
        request: &CommentWriteRequest,
        verdict: CommentVerdict,
    ) -> RepoResult<i64>;
    /// 按评论 ID 查所属文章 ID；父评论归属校验用，不限审核状态；未命中返回 `Ok(None)`。
    async fn comment_post_id(&self, comment_id: i64) -> RepoResult<Option<i64>>;
    /// 按邮箱查注册用户 ID（对齐 WP `get_user_by('email')`）；未命中返回 `Ok(None)`。
    async fn user_id_by_email(&self, email: &str) -> RepoResult<Option<i64>>;
    /// 曾批准作者豁免查询，对齐 WP `check_comment()` 口径：
    /// 邮箱命中注册用户则按 `user_id` 查已批准评论；未命中按 `author + email` 组合；邮箱为空回退作者名单列。
    async fn has_approved_comment_history(&self, author: &str, email: &str) -> RepoResult<bool>;
    /// 后台评论列表；`approved` 为 Some("1") 已审、Some("0") 待审，None 不过滤状态；`limit`/`offset` 分页。
    async fn list_admin_comments(
        &self,
        approved: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentSummary>>;
    /// 后台评论计数，过滤口径与 [`Self::list_admin_comments`] 一致。
    async fn count_admin_comments(&self, approved: Option<&str>) -> RepoResult<i64>;
    /// 后台改写评论审核状态（对齐 WP `wp_set_comment_status()`）：目标是 [`CommentVerdict`] 的落库值，
    /// 文章 `comment_count` 按「当前是否为已批准 → 目标是否为已批准」的差值调整 +1 / -1（其余转换不动计数）；
    /// 状态未变时幂等；仅作用于普通评论（`comment_type='comment'`），不存在返回 404。
    async fn set_comment_status(&self, comment_id: i64, verdict: CommentVerdict) -> RepoResult<()>;
    /// 后台编辑评论：回写作者与内容；仅普通评论，不存在返回 404。
    async fn update_comment(&self, comment_id: i64, author: &str, content: &str) -> RepoResult<()>;
    /// 永久删除评论；删除已批准评论时同步回退文章 `comment_count`；仅普通评论，不存在返回 404。
    async fn delete_comment(&self, comment_id: i64) -> RepoResult<()>;
    /// 后台按 ID 取评论摘要（供编辑页回显）。
    async fn comment_admin_by_id(&self, comment_id: i64) -> RepoResult<Option<CommentSummary>>;
    /// 评论通知收件人（G-14）：文章作者邮箱、父评论作者邮箱、评论者邮箱与 `comment_parent`。
    ///
    /// 文章行缺失时返回全空快照（不报错）；`users` 与父评论都走 LEFT JOIN，缺失即空串。
    async fn comment_notify_targets(
        &self,
        post_id: i64,
        comment_id: i64,
    ) -> RepoResult<CommentNotifyTargets>;
    async fn attachment_by_id(&self, attachment_id: i64) -> RepoResult<Option<AttachmentSummary>>;
    /// 按 ID 取附件完整记录（含元数据 JSON），删除前清点物理文件用；不存在返回 None。
    async fn attachment_record_by_id(
        &self,
        attachment_id: i64,
    ) -> RepoResult<Option<AttachmentRecord>>;
    async fn thumbnail_for_post(&self, post_id: i64) -> RepoResult<Option<AttachmentSummary>>;
    /// 批量取文章封面：按文章 ID 集合返回 `post_id -> 封面摘要`；无封面的文章不在映射中。
    async fn thumbnails_for_posts(
        &self,
        post_ids: &[i64],
    ) -> RepoResult<HashMap<i64, Option<AttachmentSummary>>>;
    /// 媒体列表；`query` 为 Some 时按标题、slug、文件名做模糊匹配，`limit`/`offset` 分页。
    async fn list_attachments(
        &self,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AttachmentRecord>>;
    /// 媒体列表总数；与 `list_attachments` 同一筛选条件。
    async fn count_attachments(&self, query: Option<&str>) -> RepoResult<i64>;
    async fn create_attachment(&self, request: &AttachmentWriteRequest) -> RepoResult<i64>;
    /// 编辑附件：回写标题、归属文章与替代文本；不存在返回 NotFound，归属文章不存在返回 InvalidInput。
    /// 不改文件本体、尺寸与 slug。
    async fn update_attachment(
        &self,
        attachment_id: i64,
        request: &AttachmentUpdateRequest,
    ) -> RepoResult<()>;
    /// 回写 `_wp_attachment_metadata`（图片旋转后宽高、文件大小与派生档会变化）。
    /// 只动元数据与该附件的修改时间，不改标题、归属与 slug。
    async fn update_attachment_metadata(
        &self,
        attachment_id: i64,
        metadata_json: &str,
    ) -> RepoResult<()>;
    /// 删除附件记录及其 postmeta；不存在返回 NotFound。不级联清理物理文件与文章封面引用。
    async fn delete_attachment(&self, attachment_id: i64) -> RepoResult<()>;
    /// 当前库记录的 schema 版本；版本表不存在或无记录时返回 0。
    async fn schema_version(&self) -> RepoResult<i64>;
    /// 启动期对齐：确保版本表存在，按注册计划向前迁移并回写当前 schema 版本，返回对齐后的版本号。
    async fn migrate_schema(&self) -> RepoResult<i64>;
}

#[allow(dead_code)]
pub struct MysqlRepo {
    pool: MySqlPool,
    options: String,
    users: String,
    posts: String,
    terms: String,
    term_taxonomy: String,
    term_relationships: String,
    comments: String,
    postmeta: String,
    usermeta: String,
    password_tokens: String,
    schema_version: String,
}

#[allow(dead_code)]
impl MysqlRepo {
    pub async fn new(config: &AppConfig) -> anyhow::Result<Self> {
        let url = config.mysql_url().ok_or_else(|| {
            anyhow::anyhow!(
                "MySQL/MariaDB 分片配置不完整；需要 DB_HOST、DB_NAME、DB_USER、DB_PASSWORD 同时存在"
            )
        })?;
        let pool_options = MySqlPoolOptions::new()
            .max_connections(config.db_pool_max_connections)
            .acquire_timeout(std::time::Duration::from_secs(
                config.db_pool_acquire_timeout_secs,
            ));
        let pool = pool_options.connect(&url).await?;
        let repo = Self {
            pool,
            options: config.table("options"),
            users: config.table("users"),
            posts: config.table("posts"),
            terms: config.table("terms"),
            term_taxonomy: config.table("term_taxonomy"),
            term_relationships: config.table("term_relationships"),
            comments: config.table("comments"),
            postmeta: config.table("postmeta"),
            usermeta: config.table("usermeta"),
            password_tokens: config.table("password_reset_tokens"),
            schema_version: migrations::version_table(&config.table_prefix),
        };
        repo.migrate_schema().await?;
        Ok(repo)
    }

    async fn recompute_term_counts(&self) -> anyhow::Result<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {term_taxonomy} tt SET count = (
                SELECT COUNT(*) FROM {term_relationships} tr
                JOIN {posts} p ON p.ID = tr.object_id
                WHERE tr.term_taxonomy_id = tt.term_taxonomy_id
                  AND p.post_type = 'post' AND p.post_status = 'publish'
            )
            "#,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
            posts = self.posts,
        )))
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

pub struct SqliteRepo {
    pool: SqlitePool,
    options: String,
    users: String,
    posts: String,
    terms: String,
    term_taxonomy: String,
    term_relationships: String,
    comments: String,
    postmeta: String,
    usermeta: String,
    password_tokens: String,
    schema_version: String,
}

impl SqliteRepo {
    pub async fn new(config: &AppConfig) -> anyhow::Result<Self> {
        let db_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/sample.sqlite");
        Self::new_at(config, db_path).await
    }

    /// 以指定数据库文件路径构造仓库；测试可为每个用例使用独立临时库，避免并发共享同一样例库。
    async fn new_at(config: &AppConfig, db_path: PathBuf) -> anyhow::Result<Self> {
        let db_url = db_path.to_string_lossy().replace('\\', "/");
        let url = format!("sqlite://{db_url}?mode=rwc");
        let pool = SqlitePool::connect(&url).await?;

        let repo = Self {
            pool,
            options: config.table("options"),
            users: config.table("users"),
            posts: config.table("posts"),
            terms: config.table("terms"),
            term_taxonomy: config.table("term_taxonomy"),
            term_relationships: config.table("term_relationships"),
            comments: config.table("comments"),
            postmeta: config.table("postmeta"),
            usermeta: config.table("usermeta"),
            password_tokens: config.table("password_reset_tokens"),
            schema_version: migrations::version_table(&config.table_prefix),
        };
        repo.init_schema().await?;
        repo.seed_from_json().await?;
        repo.migrate_schema().await?;
        Ok(repo)
    }

    async fn recompute_term_counts(&self) -> anyhow::Result<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {term_taxonomy} SET count = (
                SELECT COUNT(*) FROM {term_relationships} tr
                JOIN {posts} p ON p.ID = tr.object_id
                WHERE tr.term_taxonomy_id = {term_taxonomy}.term_taxonomy_id
                  AND p.post_type = 'post' AND p.post_status = 'publish'
            )
            "#,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
            posts = self.posts,
        )))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn init_schema(&self) -> anyhow::Result<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            CREATE TABLE IF NOT EXISTS {options} (
                option_id INTEGER PRIMARY KEY AUTOINCREMENT,
                option_name TEXT NOT NULL UNIQUE,
                option_value TEXT NOT NULL,
                autoload TEXT NOT NULL DEFAULT 'yes'
            );

            CREATE TABLE IF NOT EXISTS {users} (
                ID INTEGER PRIMARY KEY,
                user_login TEXT NOT NULL DEFAULT '',
                user_pass TEXT NOT NULL DEFAULT '',
                user_nicename TEXT NOT NULL DEFAULT '',
                user_email TEXT NOT NULL DEFAULT '',
                user_url TEXT NOT NULL DEFAULT '',
                user_registered TEXT NOT NULL DEFAULT '',
                display_name TEXT NOT NULL DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS {posts} (
                ID INTEGER PRIMARY KEY,
                post_author INTEGER NOT NULL DEFAULT 0,
                post_date TEXT NOT NULL,
                post_date_gmt TEXT NOT NULL DEFAULT '',
                post_content TEXT NOT NULL,
                post_title TEXT NOT NULL,
                post_excerpt TEXT NOT NULL,
                post_status TEXT NOT NULL DEFAULT 'publish',
                comment_status TEXT NOT NULL DEFAULT 'open',
                ping_status TEXT NOT NULL DEFAULT 'open',
                post_password TEXT NOT NULL DEFAULT '',
                post_name TEXT NOT NULL,
                to_ping TEXT NOT NULL DEFAULT '',
                pinged TEXT NOT NULL DEFAULT '',
                post_modified TEXT NOT NULL,
                post_modified_gmt TEXT NOT NULL DEFAULT '',
                post_content_filtered TEXT NOT NULL DEFAULT '',
                post_parent INTEGER NOT NULL DEFAULT 0,
                guid TEXT NOT NULL DEFAULT '',
                menu_order INTEGER NOT NULL DEFAULT 0,
                post_type TEXT NOT NULL DEFAULT 'post',
                post_mime_type TEXT NOT NULL DEFAULT '',
                comment_count INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS {terms} (
                term_id INTEGER PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                slug TEXT NOT NULL DEFAULT '',
                term_group INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS {term_taxonomy} (
                term_taxonomy_id INTEGER PRIMARY KEY,
                term_id INTEGER NOT NULL DEFAULT 0,
                taxonomy TEXT NOT NULL DEFAULT '',
                description TEXT NOT NULL DEFAULT '',
                parent INTEGER NOT NULL DEFAULT 0,
                count INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS {term_relationships} (
                object_id INTEGER NOT NULL DEFAULT 0,
                term_taxonomy_id INTEGER NOT NULL DEFAULT 0,
                term_order INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (object_id, term_taxonomy_id)
            );

            CREATE TABLE IF NOT EXISTS {postmeta} (
                meta_id INTEGER PRIMARY KEY,
                post_id INTEGER NOT NULL DEFAULT 0,
                meta_key TEXT NOT NULL DEFAULT '',
                meta_value TEXT NOT NULL DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS {usermeta} (
                umeta_id INTEGER PRIMARY KEY,
                user_id INTEGER NOT NULL DEFAULT 0,
                meta_key TEXT NOT NULL DEFAULT '',
                meta_value TEXT NOT NULL DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS {comments} (
                comment_ID INTEGER PRIMARY KEY,
                comment_post_ID INTEGER NOT NULL DEFAULT 0,
                comment_author TEXT NOT NULL DEFAULT '',
                comment_author_email TEXT NOT NULL DEFAULT '',
                comment_author_url TEXT NOT NULL DEFAULT '',
                comment_author_IP TEXT NOT NULL DEFAULT '',
                comment_date TEXT NOT NULL,
                comment_date_gmt TEXT NOT NULL DEFAULT '',
                comment_content TEXT NOT NULL,
                comment_karma INTEGER NOT NULL DEFAULT 0,
                comment_approved TEXT NOT NULL DEFAULT '1',
                comment_agent TEXT NOT NULL DEFAULT '',
                comment_type TEXT NOT NULL DEFAULT 'comment',
                comment_parent INTEGER NOT NULL DEFAULT 0,
                user_id INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS {password_tokens} (
                token TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL DEFAULT 0,
                expires_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS {posts}_type_status_date ON {posts} (post_type, post_status, post_date, ID);
            CREATE INDEX IF NOT EXISTS {posts}_post_author ON {posts} (post_author);
            CREATE INDEX IF NOT EXISTS {posts}_post_name ON {posts} (post_name);
            CREATE INDEX IF NOT EXISTS {posts}_post_type ON {posts} (post_type);
            CREATE INDEX IF NOT EXISTS {posts}_post_parent ON {posts} (post_parent);
            CREATE INDEX IF NOT EXISTS {users}_user_login ON {users} (user_login);
            CREATE INDEX IF NOT EXISTS {users}_user_nicename ON {users} (user_nicename);
            CREATE INDEX IF NOT EXISTS {term_taxonomy}_term_id ON {term_taxonomy} (term_id);
            CREATE INDEX IF NOT EXISTS {term_taxonomy}_taxonomy ON {term_taxonomy} (taxonomy);
            CREATE INDEX IF NOT EXISTS {term_relationships}_tt ON {term_relationships} (term_taxonomy_id, object_id);
            CREATE INDEX IF NOT EXISTS {postmeta}_post_key ON {postmeta} (post_id, meta_key);
            CREATE INDEX IF NOT EXISTS {postmeta}_meta_key ON {postmeta} (meta_key);
            CREATE INDEX IF NOT EXISTS {comments}_comment_post_ID ON {comments} (comment_post_ID);
            CREATE INDEX IF NOT EXISTS {comments}_comment_approved ON {comments} (comment_approved);
            CREATE INDEX IF NOT EXISTS {password_tokens}_user_id ON {password_tokens} (user_id);
            "#,
            options = self.options,
            users = self.users,
            posts = self.posts,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
            comments = self.comments,
            postmeta = self.postmeta,
            usermeta = self.usermeta,
            password_tokens = self.password_tokens,
        )))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn seed_from_json(&self) -> anyhow::Result<()> {
        let seed = load_seed()?;
        let mut tx = self.pool.begin().await?;

        for table in [
            self.comments.as_str(),
            self.postmeta.as_str(),
            self.term_relationships.as_str(),
            self.term_taxonomy.as_str(),
            self.terms.as_str(),
            self.posts.as_str(),
            self.users.as_str(),
            self.options.as_str(),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&mut *tx)
                .await?;
        }

        let s = &seed.site;
        let options = [
            ("blogname", s.title.clone()),
            ("blogdescription", s.tagline.clone()),
            ("home", s.home.clone()),
            ("posts_per_page", s.posts_per_page.to_string()),
            ("permalink_structure", s.permalink_structure.clone()),
            ("timezone_string", s.timezone_string.clone()),
            ("gmt_offset", s.gmt_offset.to_string()),
            ("date_format", s.date_format.clone()),
            ("time_format", s.time_format.clone()),
            ("comments_per_page", s.comments_per_page.to_string()),
            ("comment_order", s.comment_order.clone()),
            ("thread_comments", s.thread_comments.to_string()),
            ("thread_comments_depth", s.thread_comments_depth.to_string()),
            ("show_on_front", s.show_on_front.clone()),
            ("page_on_front", s.page_on_front.to_string()),
            ("page_for_posts", s.page_for_posts.to_string()),
        ];
        for (name, value) in options {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {options} (option_name, option_value, autoload) VALUES (?, ?, 'yes')",
                options = self.options,
            )))
            .bind(name)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }

        for user in &seed.users {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {users} (ID, user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                users = self.users,
            )))
            .bind(user.id)
            .bind(&user.user_login)
            .bind(&user.user_pass)
            .bind(&user.user_nicename)
            .bind(&user.user_email)
            .bind(&user.user_url)
            .bind(&user.user_registered)
            .bind(&user.display_name)
            .execute(&mut *tx)
            .await?;

            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                usermeta = self.usermeta,
            )))
            .bind(user.id)
            .bind(capabilities_meta_key(&self.usermeta))
            .bind("a:1:{s:13:\"administrator\";b:1;}")
            .execute(&mut *tx)
            .await?;

            for (meta_key, meta_value) in [
                ("nickname", user.nickname.as_str()),
                ("first_name", user.first_name.as_str()),
                ("last_name", user.last_name.as_str()),
            ] {
                if !meta_value.is_empty() {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                        usermeta = self.usermeta,
                    )))
                    .bind(user.id)
                    .bind(meta_key)
                    .bind(meta_value)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }

        for term in &seed.terms {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {terms} (term_id, name, slug, term_group) VALUES (?, ?, ?, 0)",
                terms = self.terms,
            )))
            .bind(term.term_id)
            .bind(&term.name)
            .bind(&term.slug)
            .execute(&mut *tx)
            .await?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {term_taxonomy} (term_taxonomy_id, term_id, taxonomy, description, parent, count) VALUES (?, ?, ?, ?, ?, ?)",
                term_taxonomy = self.term_taxonomy,
            )))
            .bind(term.term_id)
            .bind(term.term_id)
            .bind(&term.taxonomy)
            .bind(&term.description)
            .bind(term.parent)
            .bind(term.count)
            .execute(&mut *tx)
            .await?;
        }

        for post in &seed.posts {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"
                INSERT INTO {posts} (
                    ID, post_author, post_date, post_content, post_title, post_excerpt,
                    post_status, comment_status, post_name, post_modified, post_type, comment_count,
                    post_parent, menu_order, post_mime_type
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
                posts = self.posts,
            )))
            .bind(post.id)
            .bind(post.post_author)
            .bind(&post.post_date)
            .bind(&post.post_content)
            .bind(&post.post_title)
            .bind(&post.post_excerpt)
            .bind(&post.post_status)
            .bind(&post.comment_status)
            .bind(&post.post_name)
            .bind(&post.post_modified)
            .bind(&post.post_type)
            .bind(post.comment_count)
            .bind(post.post_parent)
            .bind(post.menu_order)
            .bind(&post.post_mime_type)
            .execute(&mut *tx)
            .await?;

            for term_id in &post.terms {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
                    term_relationships = self.term_relationships,
                )))
                .bind(post.id)
                .bind(term_id)
                .execute(&mut *tx)
                .await?;
            }
        }

        for meta in &seed.postmeta {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {postmeta} (meta_id, post_id, meta_key, meta_value) VALUES (?, ?, ?, ?)",
                postmeta = self.postmeta,
            )))
            .bind(meta.meta_id)
            .bind(meta.post_id)
            .bind(&meta.meta_key)
            .bind(&meta.meta_value)
            .execute(&mut *tx)
            .await?;
        }

        for comment in &seed.comments {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"
                INSERT INTO {comments} (
                    comment_ID, comment_post_ID, comment_author, comment_author_email,
                    comment_author_url, comment_author_IP, comment_date,
                    comment_content, comment_approved, comment_agent, comment_type
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
                comments = self.comments,
            )))
            .bind(comment.id)
            .bind(comment.post_id)
            .bind(&comment.author)
            .bind(&comment.email)
            .bind(&comment.url)
            .bind(&comment.ip)
            .bind(&comment.date)
            .bind(&comment.content)
            .bind(&comment.approved)
            .bind(&comment.agent)
            .bind(&comment.comment_type)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }
}

#[async_trait]
impl Repo for MysqlRepo {
    async fn schema_version(&self) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(version), 0) AS version FROM {table}",
            table = self.schema_version,
        )))
        .fetch_one(&self.pool)
        .await?;
        let version: i64 = row.try_get("version")?;
        Ok(version)
    }

    async fn migrate_schema(&self) -> RepoResult<i64> {
        sqlx::query(sqlx::AssertSqlSafe(
            migrations::mysql_create_version_table_sql(&self.schema_version),
        ))
        .execute(&self.pool)
        .await?;
        // 幂等补建找回密码令牌表：既有真实库不会重跑 init SQL，随启动迁移对齐。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            CREATE TABLE IF NOT EXISTS {password_tokens} (
                token VARCHAR(64) NOT NULL PRIMARY KEY,
                user_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
                expires_at BIGINT NOT NULL DEFAULT 0,
                KEY user_id (user_id)
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
            "#,
            password_tokens = self.password_tokens,
        )))
        .execute(&self.pool)
        .await?;
        let current = self.schema_version().await?;
        // 前向迁移占位：当前注册计划为空；后续版本 DDL 按后端在此循环内追加。
        for _ in migrations::pending_versions(current, CURRENT_SCHEMA_VERSION) {}
        if current < CURRENT_SCHEMA_VERSION {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} (version) VALUES (?)",
                table = self.schema_version,
            )))
            .bind(CURRENT_SCHEMA_VERSION)
            .execute(&self.pool)
            .await?;
        }
        Ok(CURRENT_SCHEMA_VERSION)
    }

    async fn site_options(&self) -> RepoResult<SiteOptions> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT option_name, option_value FROM {options}",
            options = self.options,
        )))
        .fetch_all(&self.pool)
        .await?;

        let mut map = HashMap::new();
        for row in rows {
            let name: String = row.try_get("option_name")?;
            let value: String = row.try_get("option_value")?;
            map.insert(name, value);
        }

        Ok(options_from_map(&map))
    }

    async fn save_site_settings(&self, request: &SettingsWriteRequest) -> RepoResult<()> {
        let posts_per_page = request.posts_per_page.max(1);
        let comments_per_page = request.comments_per_page.max(1);
        let thread_comments_depth = request.thread_comments_depth.max(1);
        let comment_order = normalize_comment_order(&request.comment_order);
        let show_on_front = normalize_show_on_front(&request.show_on_front);
        let category_base = normalize_base(&request.category_base, "category");
        let tag_base = normalize_base(&request.tag_base, "tag");
        let timezone_string = request.timezone_string.trim().to_string();
        let gmt_offset = request.gmt_offset;

        let mut tx = self.pool.begin().await?;
        let settings = [
            ("blogname", request.title.clone()),
            ("blogdescription", request.tagline.clone()),
            ("home", request.home.trim_matches('/').to_string()),
            ("siteurl", request.site_url.trim_matches('/').to_string()),
            ("posts_per_page", posts_per_page.to_string()),
            ("permalink_structure", request.permalink_structure.clone()),
            ("category_base", category_base),
            ("tag_base", tag_base),
            ("timezone_string", timezone_string),
            ("gmt_offset", gmt_offset.to_string()),
            ("date_format", request.date_format.clone()),
            ("time_format", request.time_format.clone()),
            ("comments_per_page", comments_per_page.to_string()),
            ("comment_order", comment_order),
            (
                "thread_comments",
                if request.thread_comments {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            ("thread_comments_depth", thread_comments_depth.to_string()),
            ("show_on_front", show_on_front),
            ("page_on_front", request.page_on_front.max(0).to_string()),
            ("page_for_posts", request.page_for_posts.max(0).to_string()),
            (
                "upload_mimes",
                normalize_upload_mimes(&request.allowed_upload_mimes),
            ),
            (
                "comment_moderation",
                if request.comment_moderation {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "comment_previously_approved",
                if request.comment_previously_approved {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "moderation_keys",
                request.moderation_keys.trim().to_string(),
            ),
            (
                "comment_max_links",
                request.comment_max_links.max(0).to_string(),
            ),
            (
                "disallowed_keys",
                request.disallowed_keys.trim().to_string(),
            ),
            (
                "comments_notify",
                if request.comments_notify {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "moderation_notify",
                if request.moderation_notify {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "show_avatars",
                if request.show_avatars {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "avatar_default",
                crate::util::normalize_avatar_default(&request.avatar_default),
            ),
            ("admin_email", request.admin_email.trim().to_string()),
            (
                "default_category",
                request.default_category.max(0).to_string(),
            ),
            (
                "wp_page_for_privacy_policy",
                request.page_for_privacy_policy.max(0).to_string(),
            ),
            (
                "blog_public",
                if request.blog_public {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "default_comment_status",
                normalize_comment_status(&request.default_comment_status),
            ),
            (
                "thumbnail_size_w",
                request.thumbnail_size_w.max(0).to_string(),
            ),
            (
                "thumbnail_size_h",
                request.thumbnail_size_h.max(0).to_string(),
            ),
            ("medium_size_w", request.medium_size_w.max(0).to_string()),
            ("medium_size_h", request.medium_size_h.max(0).to_string()),
            ("large_size_w", request.large_size_w.max(0).to_string()),
            ("large_size_h", request.large_size_h.max(0).to_string()),
        ];

        for (name, value) in settings {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"
                INSERT INTO {options} (option_name, option_value, autoload) VALUES (?, ?, 'yes')
                ON DUPLICATE KEY UPDATE option_value = VALUES(option_value)
                "#,
                options = self.options,
            )))
            .bind(name)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn list_posts(&self, limit: i64, offset: i64) -> RepoResult<Vec<PostRow>> {
        let sticky = self.sticky_post_ids().await?;
        let (order, sticky_binds) = if sticky.is_empty() {
            ("ORDER BY post_date DESC, ID DESC".to_string(), Vec::new())
        } else {
            let placeholders = sticky.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            (
                format!(
                    "ORDER BY CASE WHEN ID IN ({placeholders}) THEN 0 ELSE 1 END, post_date DESC, ID DESC"
                ),
                sticky,
            )
        };
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
            {order}
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
            order = order,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql));
        for id in &sticky_binds {
            query = query.bind(*id);
        }
        query = query.bind(limit).bind(offset);
        let posts = query.fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_published_posts(&self) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {posts} WHERE post_type = 'post' AND post_status = 'publish'",
            posts = self.posts,
        )))
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn get_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'post' AND post_status = 'publish'
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn get_page_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'page' AND post_status = 'publish'
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn list_pages(&self) -> RepoResult<Vec<PostRow>> {
        let pages = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'page' AND post_status = 'publish'
            ORDER BY post_parent ASC, menu_order ASC, ID ASC
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .fetch_all(&self.pool)
        .await?;
        Ok(pages)
    }

    async fn author_display_meta(&self, user_id: i64) -> RepoResult<HashMap<String, String>> {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_key, meta_value FROM {usermeta} WHERE user_id = ?",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await;
        let rows = match result {
            Ok(rows) => rows,
            Err(err) if is_unknown_table_error(&err) => return Ok(HashMap::new()),
            Err(err) => return Err(RepoError::from(err)),
        };
        let mut meta = HashMap::new();
        for row in rows {
            let key: String = row.try_get("meta_key")?;
            let value: String = row.try_get("meta_value")?;
            meta.insert(key, value);
        }
        Ok(meta)
    }

    async fn author(&self, author_id: i64) -> RepoResult<Author> {
        let row = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE ID = ?",
            users = self.users,
        )))
        .bind(author_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(Author {
                id: author_id,
                display_name: "未命名作者".to_string(),
                nicename: String::new(),
            });
        };
        let meta = self.author_display_meta(row.id).await?;
        let display = resolve_author_display(
            &row.display_name,
            meta.get("nickname").map(String::as_str).unwrap_or_default(),
            meta.get("first_name")
                .map(String::as_str)
                .unwrap_or_default(),
            meta.get("last_name")
                .map(String::as_str)
                .unwrap_or_default(),
            &row.user_login,
        );
        Ok(Author {
            id: row.id,
            display_name: display,
            nicename: row.user_nicename.clone(),
        })
    }

    async fn authors_by_ids(&self, author_ids: &[i64]) -> RepoResult<HashMap<i64, Author>> {
        let mut map = HashMap::new();
        if author_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = author_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let users_sql = format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE ID IN ({placeholders})",
            users = self.users,
        );
        let mut user_query = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(users_sql));
        for id in author_ids {
            user_query = user_query.bind(*id);
        }
        let users = user_query.fetch_all(&self.pool).await?;

        let meta_sql = format!(
            "SELECT CAST(user_id AS SIGNED) AS user_id, meta_key, meta_value FROM {usermeta} WHERE user_id IN ({placeholders})",
            usermeta = self.usermeta,
        );
        let mut meta_query = sqlx::query(sqlx::AssertSqlSafe(meta_sql));
        for id in author_ids {
            meta_query = meta_query.bind(*id);
        }
        let meta_rows = match meta_query.fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(err) if is_unknown_table_error(&err) => Vec::new(),
            Err(err) => return Err(RepoError::from(err)),
        };
        let mut meta_by_user: HashMap<i64, HashMap<String, String>> = HashMap::new();
        for row in meta_rows {
            let uid: i64 = row.try_get("user_id")?;
            let key: String = row.try_get("meta_key")?;
            let value: String = row.try_get("meta_value")?;
            meta_by_user.entry(uid).or_default().insert(key, value);
        }

        for row in users {
            let meta = meta_by_user.get(&row.id);
            let display = resolve_author_display(
                &row.display_name,
                meta.and_then(|m| m.get("nickname"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                meta.and_then(|m| m.get("first_name"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                meta.and_then(|m| m.get("last_name"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                &row.user_login,
            );
            map.insert(
                row.id,
                Author {
                    id: row.id,
                    display_name: display,
                    nicename: row.user_nicename.clone(),
                },
            );
        }
        for id in author_ids {
            map.entry(*id).or_insert_with(|| Author {
                id: *id,
                display_name: "未命名作者".to_string(),
                nicename: String::new(),
            });
        }
        Ok(map)
    }

    async fn author_by_nicename(&self, nicename: &str) -> RepoResult<Option<Author>> {
        let row = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE user_nicename = ? LIMIT 1",
            users = self.users,
        )))
        .bind(nicename)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let meta = self.author_display_meta(row.id).await?;
        let display = resolve_author_display(
            &row.display_name,
            meta.get("nickname").map(String::as_str).unwrap_or_default(),
            meta.get("first_name")
                .map(String::as_str)
                .unwrap_or_default(),
            meta.get("last_name")
                .map(String::as_str)
                .unwrap_or_default(),
            &row.user_login,
        );
        Ok(Some(Author {
            id: row.id,
            display_name: display,
            nicename: row.user_nicename.clone(),
        }))
    }

    async fn admin_credentials_by_login(&self, login: &str) -> RepoResult<Option<AdminCredential>> {
        let row = sqlx::query_as::<_, AdminCredential>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, display_name, user_pass FROM {users} WHERE user_login = ? LIMIT 1",
            users = self.users,
        )))
        .bind(login)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn user_capabilities_meta(&self, user_id: i64) -> RepoResult<Option<String>> {
        let meta_key = capabilities_meta_key(&self.usermeta);
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_value FROM {usermeta} WHERE user_id = ? AND meta_key = ? LIMIT 1",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .bind(meta_key)
        .fetch_optional(&self.pool)
        .await;

        let row = match result {
            Ok(row) => row,
            Err(err) if is_unknown_table_error(&err) => return Ok(None),
            Err(err) => return Err(RepoError::from(err)),
        };

        Ok(row
            .map(|row| row.try_get::<String, _>("meta_value"))
            .transpose()?)
    }

    async fn update_user_password_hash(&self, user_id: i64, password_hash: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {users} SET user_pass = ? WHERE ID = ?",
            users = self.users,
        )))
        .bind(password_hash)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_admin_users(&self) -> RepoResult<Vec<AdminUserView>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, user_email, display_name, user_nicename FROM {users} ORDER BY ID ASC",
            users = self.users,
        )))
        .fetch_all(&self.pool)
        .await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let roles = match self.user_capabilities_meta(id).await? {
                Some(meta) => wp_capability_roles(&meta),
                None => Vec::new(),
            };
            let meta = self.author_display_meta(id).await?;
            users.push(AdminUserView {
                id,
                user_login: row.try_get("user_login")?,
                user_email: row.try_get("user_email")?,
                display_name: row.try_get("display_name")?,
                user_nicename: row.try_get("user_nicename")?,
                roles,
                nickname: meta.get("nickname").cloned().unwrap_or_default(),
                first_name: meta.get("first_name").cloned().unwrap_or_default(),
                last_name: meta.get("last_name").cloned().unwrap_or_default(),
                description: meta.get("description").cloned().unwrap_or_default(),
            });
        }
        Ok(users)
    }
    async fn list_users_filtered(
        &self,
        filter: &AdminUserFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AdminUserView>> {
        let capabilities_key = capabilities_meta_key(&self.usermeta);
        let (clause, params) =
            admin_user_filter_clause(&self.users, &self.usermeta, &capabilities_key, filter);
        let sql = format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, user_email, display_name, user_nicename FROM {users} {clause} ORDER BY ID ASC LIMIT ? OFFSET ?",
            users = self.users,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let rows = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let roles = match self.user_capabilities_meta(id).await? {
                Some(meta) => wp_capability_roles(&meta),
                None => Vec::new(),
            };
            let meta = self.author_display_meta(id).await?;
            users.push(AdminUserView {
                id,
                user_login: row.try_get("user_login")?,
                user_email: row.try_get("user_email")?,
                display_name: row.try_get("display_name")?,
                user_nicename: row.try_get("user_nicename")?,
                roles,
                nickname: meta.get("nickname").cloned().unwrap_or_default(),
                first_name: meta.get("first_name").cloned().unwrap_or_default(),
                last_name: meta.get("last_name").cloned().unwrap_or_default(),
                description: meta.get("description").cloned().unwrap_or_default(),
            });
        }
        Ok(users)
    }

    async fn count_users_filtered(&self, filter: &AdminUserFilter) -> RepoResult<i64> {
        let capabilities_key = capabilities_meta_key(&self.usermeta);
        let (clause, params) =
            admin_user_filter_clause(&self.users, &self.usermeta, &capabilities_key, filter);
        let sql = format!(
            "SELECT COUNT(*) AS total FROM {users} {clause}",
            users = self.users,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn delete_user(&self, user_id: i64, reassign_to: Option<i64>) -> RepoResult<()> {
        let count_sql = format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE ID = ?",
            users = self.users,
        );
        let existing = sqlx::query(sqlx::AssertSqlSafe(count_sql.clone()))
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?;
        let total: i64 = existing.try_get("total")?;
        if total == 0 {
            return Err(RepoError::NotFound("用户不存在".to_string()));
        }
        if let Some(target) = reassign_to {
            if target == user_id {
                return Err(RepoError::InvalidInput(
                    "不能把内容转移给被删除的用户".to_string(),
                ));
            }
            let target_row = sqlx::query(sqlx::AssertSqlSafe(count_sql))
                .bind(target)
                .fetch_one(&self.pool)
                .await?;
            let target_total: i64 = target_row.try_get("total")?;
            if target_total == 0 {
                return Err(RepoError::InvalidInput("接收内容的用户不存在".to_string()));
            }
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_author = ? WHERE post_author = ?",
            posts = self.posts,
        )))
        .bind(reassign_to.unwrap_or(0))
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        // 样例库可能缺 usermeta 表：缺表时跳过，不让删用户整体失败。
        if let Err(err) = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {usermeta} WHERE user_id = ?",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .execute(&mut *tx)
        .await
            && !is_unknown_table_error(&err)
        {
            return Err(err.into());
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {users} WHERE ID = ?",
            users = self.users,
        )))
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn admin_user_login_taken(&self, login: &str) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE user_login = ?",
            users = self.users,
        )))
        .bind(login)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total > 0)
    }

    async fn admin_user_email_taken(&self, email: &str) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE user_email = ?",
            users = self.users,
        )))
        .bind(email)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total > 0)
    }

    async fn create_admin_user(&self, input: &NewAdminUser) -> RepoResult<i64> {
        if self.admin_user_login_taken(&input.user_login).await? {
            return Err(RepoError::Conflict("登录名已存在".to_string()));
        }
        if self.admin_user_email_taken(&input.user_email).await? {
            return Err(RepoError::Conflict("邮箱已存在".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {users} (ID, user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name)
            VALUES (NULL, ?, ?, ?, ?, '', ?, ?)
            "#,
            users = self.users,
        )))
        .bind(&input.user_login)
        .bind(&input.password_hash)
        .bind(&input.user_login)
        .bind(&input.user_email)
        .bind(&now)
        .bind(&input.display_name)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT CAST(LAST_INSERT_ID() AS SIGNED) AS id")
            .fetch_one(&mut *tx)
            .await?;
        let user_id: i64 = id_row.try_get("id")?;

        let capabilities = serialize_capabilities(&input.roles);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .bind(capabilities_meta_key(&self.usermeta))
        .bind(&capabilities)
        .execute(&mut *tx)
        .await?;

        if !input.display_name.is_empty() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, 'nickname', ?)",
                usermeta = self.usermeta,
            )))
            .bind(user_id)
            .bind(&input.display_name)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(user_id)
    }

    async fn update_admin_user(&self, id: i64, input: &AdminUserUpdate) -> RepoResult<bool> {
        let exists = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT ID FROM {users} WHERE ID = ?",
            users = self.users
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        if exists.is_none() {
            return Ok(false);
        }

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {users} SET display_name = ?, user_email = ? WHERE ID = ?",
            users = self.users,
        )))
        .bind(&input.display_name)
        .bind(&input.user_email)
        .bind(id)
        .execute(&self.pool)
        .await?;

        if let Some(roles) = &input.roles {
            let serialized = serialize_capabilities(roles);
            let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {usermeta} SET meta_value = ? WHERE user_id = ? AND meta_key = ?",
                usermeta = self.usermeta,
            )))
            .bind(&serialized)
            .bind(id)
            .bind(capabilities_meta_key(&self.usermeta))
            .execute(&self.pool)
            .await?;
            if updated.rows_affected() == 0 {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                    usermeta = self.usermeta,
                )))
                .bind(id)
                .bind(capabilities_meta_key(&self.usermeta))
                .bind(&serialized)
                .execute(&self.pool)
                .await?;
            }
        }

        self.upsert_user_meta(id, "nickname", &input.nickname)
            .await?;
        self.upsert_user_meta(id, "first_name", &input.first_name)
            .await?;
        self.upsert_user_meta(id, "last_name", &input.last_name)
            .await?;
        self.upsert_user_meta(id, "description", &input.description)
            .await?;

        if let Some(hash) = &input.password_hash {
            self.update_user_password_hash(id, hash).await?;
        }
        Ok(true)
    }
    async fn find_reset_user(&self, login_or_email: &str) -> RepoResult<Option<ResetUser>> {
        let row = sqlx::query_as::<_, ResetUser>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, user_email FROM {users} WHERE user_login = ? OR user_email = ? LIMIT 1",
            users = self.users,
        )))
        .bind(login_or_email)
        .bind(login_or_email)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn create_reset_token(
        &self,
        user_id: i64,
        token: &str,
        expires_at: i64,
    ) -> RepoResult<()> {
        // 同一用户只保留最新令牌：先清掉旧令牌再落新的，避免历史链接多份可用。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {password_tokens} WHERE user_id = ?",
            password_tokens = self.password_tokens,
        )))
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {password_tokens} (token, user_id, expires_at) VALUES (?, ?, ?)",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .bind(user_id)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn take_reset_token(&self, token: &str) -> RepoResult<Option<ResetToken>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT token, CAST(user_id AS SIGNED) AS user_id, CAST(expires_at AS SIGNED) AS expires_at FROM {password_tokens} WHERE token = ? LIMIT 1",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Some(ResetToken {
                token: row.try_get("token")?,
                user_id: row.try_get("user_id")?,
                expires_at: row.try_get("expires_at")?,
            }),
            None => None,
        })
    }

    async fn consume_reset_token(&self, token: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {password_tokens} WHERE token = ?",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 写入单条用户元数据：存在则更新，缺失则插入（昵称 / 名 / 姓 / 简介等）。
    async fn upsert_user_meta(&self, user_id: i64, key: &str, value: &str) -> RepoResult<()> {
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {usermeta} SET meta_value = ? WHERE user_id = ? AND meta_key = ?",
            usermeta = self.usermeta,
        )))
        .bind(value)
        .bind(user_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                usermeta = self.usermeta,
            )))
            .bind(user_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn list_posts_by_author(
        &self,
        author_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_author = ? AND post_type = 'post' AND post_status = 'publish'
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(author_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_author(&self, author_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {posts} WHERE post_author = ? AND post_type = 'post' AND post_status = 'publish'",
            posts = self.posts,
        )))
        .bind(author_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn search_posts(
        &self,
        keyword: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let like = format!("%{}%", escape_like(keyword));
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND (post_title LIKE ? ESCAPE '!' OR post_excerpt LIKE ? ESCAPE '!' OR post_content LIKE ? ESCAPE '!')
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(&like)
        .bind(&like)
        .bind(&like)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_search_posts(&self, keyword: &str) -> RepoResult<i64> {
        let like = format!("%{}%", escape_like(keyword));
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND (post_title LIKE ? ESCAPE '!' OR post_excerpt LIKE ? ESCAPE '!' OR post_content LIKE ? ESCAPE '!')
            "#,
            posts = self.posts,
        )))
        .bind(&like)
        .bind(&like)
        .bind(&like)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("total")?)
    }

    async fn list_posts_by_date_range(
        &self,
        from: &str,
        to: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND post_date >= ? AND post_date <= ?
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(from)
        .bind(to)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_date_range(&self, from: &str, to: &str) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND post_date >= ? AND post_date <= ?
            "#,
            posts = self.posts,
        )))
        .bind(from)
        .bind(to)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("total")?)
    }

    async fn get_private_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'post' AND post_status = 'private'
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn post_distribution(&self) -> RepoResult<Vec<(String, i64)>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT post_type, post_status, COUNT(*) AS total
            FROM {posts}
            GROUP BY post_type, post_status
            "#,
            posts = self.posts,
        )))
        .fetch_all(&self.pool)
        .await?;
        let mut distribution = Vec::new();
        for row in rows {
            let post_type: String = row.try_get("post_type")?;
            let status: String = row.try_get("post_status")?;
            let total: i64 = row.try_get("total")?;
            distribution.push((format!("{post_type}:{status}"), total));
        }
        Ok(distribution)
    }

    async fn list_admin_posts(
        &self,
        post_type: &str,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let status_clause = post_status_clause(status);
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = ?
            {status}
            ORDER BY post_modified DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
            status = status_clause,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql)).bind(post_type);
        if let Some(status) = status {
            query = query.bind(status);
        }
        let posts = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_admin_posts(&self, post_type: &str, status: Option<&str>) -> RepoResult<i64> {
        let status_clause = post_status_clause(status);
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = ?
            {status}
            "#,
            posts = self.posts,
            status = status_clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(post_type);
        if let Some(status) = status {
            query = query.bind(status);
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn list_admin_posts_filtered(
        &self,
        filter: &AdminPostFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let (clause, params) =
            admin_post_filter_clause(&self.posts, &self.term_relationships, filter);
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            {clause}
            ORDER BY post_modified DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
            clause = clause,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let posts = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_admin_posts_filtered(&self, filter: &AdminPostFilter) -> RepoResult<i64> {
        let (clause, params) =
            admin_post_filter_clause(&self.posts, &self.term_relationships, filter);
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            {clause}
            "#,
            posts = self.posts,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn get_post_by_id(&self, post_id: i64) -> RepoResult<Option<PostRow>> {
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE ID = ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn list_admin_terms(&self, taxonomy: Option<&str>) -> RepoResult<Vec<TermSummary>> {
        let terms = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy,
                   tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE (? IS NULL OR tt.taxonomy = ?)
            ORDER BY tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(taxonomy)
        .bind(taxonomy)
        .fetch_all(&self.pool)
        .await?;
        Ok(terms)
    }

    async fn get_term_by_id(&self, term_id: i64) -> RepoResult<Option<TermSummary>> {
        let term = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy,
                   tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE t.term_id = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(term)
    }

    async fn upsert_term(&self, request: &TermWriteRequest) -> RepoResult<i64> {
        let taxonomy = normalize_taxonomy(&request.taxonomy);
        let slug = if request.slug.trim().is_empty() {
            slugify(&request.name)
        } else {
            slugify(&request.slug)
        };
        let parent = request.parent_id.max(0);

        // 对齐 WP：同 taxonomy 下 slug 或 name 已存在时复用已有术语，不重复建。
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = ? AND (t.slug = ? OR t.name = ?)
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&taxonomy)
        .bind(&slug)
        .bind(&request.name)
        .fetch_optional(&self.pool)
        .await?
        {
            let existing: i64 = row.try_get("id")?;
            return Ok(existing);
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {terms} (name, slug, term_group) VALUES (?, ?, 0)",
            terms = self.terms,
        )))
        .bind(&request.name)
        .bind(&slug)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT CAST(LAST_INSERT_ID() AS SIGNED) AS id")
            .fetch_one(&mut *tx)
            .await?;
        let term_id: i64 = id_row.try_get("id")?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {term_taxonomy} (term_id, taxonomy, description, parent, count) VALUES (?, ?, ?, ?, 0)",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .bind(&taxonomy)
        .bind(&request.description)
        .bind(parent)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(term_id)
    }

    async fn update_term(&self, term_id: i64, request: &TermWriteRequest) -> RepoResult<()> {
        if self.get_term_by_id(term_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到分类或标签".to_string()));
        }
        let taxonomy = normalize_taxonomy(&request.taxonomy);
        let slug = if request.slug.trim().is_empty() {
            slugify(&request.name)
        } else {
            slugify(&request.slug)
        };
        let parent = request.parent_id.max(0);
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {terms} SET name = ?, slug = ? WHERE term_id = ?",
            terms = self.terms,
        )))
        .bind(&request.name)
        .bind(&slug)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {term_taxonomy} SET taxonomy = ?, description = ?, parent = ? WHERE term_id = ?",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&taxonomy)
        .bind(&request.description)
        .bind(parent)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn delete_term(&self, term_id: i64) -> RepoResult<()> {
        let Some(term) = self.get_term_by_id(term_id).await? else {
            return Err(RepoError::NotFound("未找到分类或标签".to_string()));
        };
        let options = self.site_options().await?;
        if term.taxonomy == "category"
            && options.default_category > 0
            && term.id == options.default_category
        {
            return Err(RepoError::InvalidInput(
                "默认分类不可删除，请先在站点设置中更换默认分类".to_string(),
            ));
        }
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE term_taxonomy_id IN (SELECT term_taxonomy_id FROM {term_taxonomy} WHERE term_id = ?)",
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_taxonomy} WHERE term_id = ?",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {terms} WHERE term_id = ? AND NOT EXISTS (SELECT 1 FROM {term_taxonomy} tt WHERE tt.term_id = ?)",
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn upsert_post(&self, request: &PostWriteRequest) -> RepoResult<i64> {
        let now = chrono_now_string();
        let author_id = request.author_id.unwrap_or(1);
        let comment_status = if request.comment_status.is_empty() {
            "open".to_string()
        } else {
            request.comment_status.clone()
        };
        let mut status = normalize_post_status(&request.status);
        // 定时发布：按站点本地时间录入、入库换算成 UTC；时刻已过则直接落为 publish。
        let mut post_date = now.clone();
        if status == "future" {
            let offset_minutes = site_time::offset_minutes(self.site_options().await?.gmt_offset);
            if let Some(utc) =
                resolve_scheduled_utc(request.scheduled_at.as_deref(), offset_minutes)?
            {
                if utc.as_str() <= now.as_str() {
                    status = "publish".to_string();
                }
                post_date = utc;
            }
        }
        let post_type = normalize_post_type(&request.post_type);
        let parent_id = request.parent_id.unwrap_or(0).max(0);
        let menu_order = request.menu_order.unwrap_or(0);
        let slug = self
            .unique_post_slug(&post_type, &request.slug, &request.title, 0)
            .await?;

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title,
                post_excerpt, post_status, comment_status, post_name,
                post_modified, post_modified_gmt, post_type,
                to_ping, pinged, post_content_filtered,
                comment_count, post_parent, menu_order, post_mime_type, post_password
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', '', '', 0, ?, ?, '', ?)
            "#,
            posts = self.posts,
        )))
        .bind(author_id)
        .bind(&post_date)
        .bind(&post_date)
        .bind(&request.content)
        .bind(&request.title)
        .bind(&request.excerpt)
        .bind(&status)
        .bind(&comment_status)
        .bind(&slug)
        .bind(&now)
        .bind(&now)
        .bind(&post_type)
        .bind(parent_id)
        .bind(menu_order)
        .bind(request.password.clone().unwrap_or_default())
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT CAST(LAST_INSERT_ID() AS SIGNED) AS id")
            .fetch_one(&mut *tx)
            .await?;
        let post_id: i64 = id_row.try_get("id")?;

        for term_id in &request.terms {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
                term_relationships = self.term_relationships,
            )))
            .bind(post_id)
            .bind(term_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.set_thumbnail(post_id, request.thumbnail_id).await?;
        // 文章格式（G-21）：`None` = 未提交（保留既有格式）。
        if let Some(format) = request.format.as_deref() {
            self.set_post_format(post_id, format).await?;
        }
        self.recompute_term_counts().await?;
        Ok(post_id)
    }

    async fn post_password(&self, post_id: i64) -> RepoResult<String> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT post_password FROM {posts} WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(String::new());
        };
        let password: Option<String> = row.try_get("post_password")?;
        Ok(password.unwrap_or_default())
    }

    async fn protected_post_ids(&self, ids: &[i64]) -> RepoResult<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS ID FROM {posts} WHERE post_password <> '' AND ID IN ({placeholders})",
            posts = self.posts,
        )));
        for id in ids {
            query = query.bind(id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        let mut protected = Vec::with_capacity(rows.len());
        for row in rows {
            protected.push(row.try_get::<i64, _>("ID")?);
        }
        Ok(protected)
    }

    async fn update_post(&self, post_id: i64, request: &PostWriteRequest) -> RepoResult<()> {
        let existing = match self.get_post_by_id(post_id).await? {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到文章".to_string())),
        };
        let now = chrono_now_string();
        let mut status = normalize_post_status(&request.status);
        // 定时发布：提交了本地时刻即换算成 UTC 重排期；未提交且原状态已是 future 时沿用原时刻，
        // 换算结果已不晚于当前时刻则直接落为 publish（对齐 WP 按日期判定状态的思路）。
        let mut scheduled_date: Option<String> = None;
        if status == "future" {
            let offset_minutes = site_time::offset_minutes(self.site_options().await?.gmt_offset);
            let resolved = resolve_scheduled_utc(request.scheduled_at.as_deref(), offset_minutes)?;
            let utc = match resolved {
                Some(value) => value,
                None if existing.status == "future" => existing.date.clone(),
                None => {
                    return Err(RepoError::InvalidInput(
                        "定时发布需填写发布日期".to_string(),
                    ));
                }
            };
            if utc.as_str() <= now.as_str() {
                status = "publish".to_string();
            }
            scheduled_date = Some(utc);
        }
        let post_type = normalize_post_type(&request.post_type);
        let slug = self
            .unique_post_slug(&post_type, &request.slug, &request.title, post_id)
            .await?;
        let comment_status = if request.comment_status.is_empty() {
            "open".to_string()
        } else {
            request.comment_status.clone()
        };
        let mut tx = self.pool.begin().await?;

        // 覆盖前把当前内容存为修订快照（post_type='revision'，post_parent 指向主文章）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title,
                post_excerpt, post_status, comment_status, post_name,
                post_modified, post_modified_gmt, post_type,
                to_ping, pinged, post_content_filtered,
                comment_count, post_parent, menu_order, post_mime_type
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'revision', '', '', '', ?, ?, ?, '')
            "#,
            posts = self.posts,
        )))
        .bind(existing.author_id)
        .bind(&existing.date)
        .bind(&existing.date)
        .bind(&existing.content)
        .bind(&existing.title)
        .bind(&existing.excerpt)
        .bind(&existing.status)
        .bind(&existing.comment_status)
        .bind(&existing.slug)
        .bind(&existing.modified)
        .bind(&existing.modified)
        .bind(existing.comment_count)
        .bind(post_id)
        .bind(existing.menu_order)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_content = ?, post_excerpt = ?, post_name = ?,
                post_status = ?, post_type = ?, comment_status = ?,
                post_password = COALESCE(?, post_password),
                post_modified = ?, post_modified_gmt = ?
            WHERE ID = ?
            "#,
            posts = self.posts,
        )))
        .bind(&request.title)
        .bind(&request.content)
        .bind(&request.excerpt)
        .bind(&slug)
        .bind(&status)
        .bind(&post_type)
        .bind(&comment_status)
        .bind(&request.password)
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        // 定时发布：把重排后的 UTC 时刻写回 post_date / post_date_gmt（普通更新不动发布日期）。
        if let Some(date) = scheduled_date.as_deref() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET post_date = ?, post_date_gmt = ? WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(date)
            .bind(date)
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            DELETE FROM {term_relationships}
            WHERE object_id = ? AND term_taxonomy_id NOT IN (
                SELECT term_taxonomy_id FROM {term_taxonomy} WHERE taxonomy = 'post_format'
            )
            "#,
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        for term_id in &request.terms {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
                term_relationships = self.term_relationships,
            )))
            .bind(post_id)
            .bind(term_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.set_thumbnail(post_id, request.thumbnail_id).await?;
        // 文章格式（G-21）：`None` = 未提交（保留既有格式，关系已在上面按 taxonomy 保住）。
        if let Some(format) = request.format.as_deref() {
            self.set_post_format(post_id, format).await?;
        }
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn list_revisions(&self, parent_id: i64) -> RepoResult<Vec<PostRow>> {
        let rows = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'revision' AND post_parent = ?
            ORDER BY post_modified DESC, ID DESC
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
        )))
        .bind(parent_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn restore_revision(&self, post_id: i64, rev_id: i64) -> RepoResult<()> {
        let existing = match self.get_post_by_id(post_id).await? {
            Some(row) if row.post_type != "revision" => row,
            Some(_) => return Err(RepoError::NotFound("未找到文章".to_string())),
            None => return Err(RepoError::NotFound("未找到文章".to_string())),
        };
        let revision = match self.get_post_by_id(rev_id).await? {
            Some(row) if row.post_type == "revision" && row.parent_id == post_id => row,
            Some(_) => {
                return Err(RepoError::InvalidInput(
                    "该修订记录不属于当前文章".to_string(),
                ));
            }
            None => return Err(RepoError::NotFound("未找到修订记录".to_string())),
        };
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        // 还原前把当前版本存为修订快照（保留回退点，与 update_post 留档口径一致）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title,
                post_excerpt, post_status, comment_status, post_name,
                post_modified, post_modified_gmt, post_type,
                to_ping, pinged, post_content_filtered,
                comment_count, post_parent, menu_order, post_mime_type
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'revision', '', '', '', ?, ?, ?, '')
            "#,
            posts = self.posts,
        )))
        .bind(existing.author_id)
        .bind(&existing.date)
        .bind(&existing.date)
        .bind(&existing.content)
        .bind(&existing.title)
        .bind(&existing.excerpt)
        .bind(&existing.status)
        .bind(&existing.comment_status)
        .bind(&existing.slug)
        .bind(&existing.modified)
        .bind(&existing.modified)
        .bind(existing.comment_count)
        .bind(post_id)
        .bind(existing.menu_order)
        .execute(&mut *tx)
        .await?;

        // 全量复制快照内容回主文章；类型/父级/评论计数/术语关联/特色封面保持当前版本。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_content = ?, post_excerpt = ?, post_name = ?,
                post_status = ?, comment_status = ?, post_author = ?, menu_order = ?,
                post_modified = ?, post_modified_gmt = ?
            WHERE ID = ?
            "#,
            posts = self.posts,
        )))
        .bind(&revision.title)
        .bind(&revision.content)
        .bind(&revision.excerpt)
        .bind(&revision.slug)
        .bind(&revision.status)
        .bind(&revision.comment_status)
        .bind(revision.author_id)
        .bind(revision.menu_order)
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn trash_post(&self, post_id: i64) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let now = chrono_now_string();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'trash', post_modified = ?, post_modified_gmt = ? WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn restore_post(&self, post_id: i64) -> RepoResult<()> {
        let Some(row) = self.get_post_by_id(post_id).await? else {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        };
        if row.status != "trash" {
            return Err(RepoError::InvalidInput(
                "仅回收站中的文章可恢复".to_string(),
            ));
        }
        let now = chrono_now_string();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'publish', post_modified = ?, post_modified_gmt = ? WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn publish_due_future_posts(&self, now: &str) -> RepoResult<u64> {
        // DATETIME 列统一 CAST(... AS CHAR) 后再与字符串比较，避免驱动侧做隐式时区换算。
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'publish' WHERE post_type = 'post' AND post_status = 'future' AND CAST(post_date AS CHAR) <= ?",
            posts = self.posts,
        )))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
    async fn sticky_post_ids(&self) -> RepoResult<Vec<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT option_value FROM {options} WHERE option_name = 'sticky_posts'",
            options = self.options,
        )))
        .fetch_optional(&self.pool)
        .await?;
        let raw: Option<String> = match row {
            Some(r) => Some(r.try_get("option_value")?),
            None => None,
        };
        Ok(raw.as_deref().map(parse_id_list).unwrap_or_default())
    }

    async fn set_sticky(&self, post_id: i64, sticky: bool) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let mut ids = self.sticky_post_ids().await?;
        if sticky {
            if !ids.contains(&post_id) {
                ids.push(post_id);
            }
        } else {
            ids.retain(|&id| id != post_id);
        }
        let value = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {options} (option_name, option_value, autoload) VALUES ('sticky_posts', ?, 'yes')
             ON DUPLICATE KEY UPDATE option_value = VALUES(option_value)",
            options = self.options,
        )))
        .bind(&value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_post_permanently(&self, post_id: i64) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id = ?",
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ?",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        // 级联清理该主文章的修订快照及其关系 / 元数据。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id IN (SELECT ID FROM {posts} WHERE post_type = 'revision' AND post_parent = ?)",
            term_relationships = self.term_relationships,
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id IN (SELECT ID FROM {posts} WHERE post_type = 'revision' AND post_parent = ?)",
            postmeta = self.postmeta,
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE post_type = 'revision' AND post_parent = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn slug_exists(&self, post_type: &str, slug: &str, exclude_id: i64) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS n FROM {posts} WHERE post_type = ? AND post_name = ? AND ID <> ?",
            posts = self.posts,
        )))
        .bind(post_type)
        .bind(slug)
        .bind(exclude_id)
        .fetch_one(&self.pool)
        .await?;
        let n: i64 = row.try_get("n")?;
        Ok(n > 0)
    }

    async fn set_thumbnail(&self, post_id: i64, thumbnail_id: Option<i64>) -> RepoResult<()> {
        match thumbnail_id {
            None => Ok(()),
            Some(id) if id <= 0 => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id'",
                    postmeta = self.postmeta,
                )))
                .bind(post_id)
                .execute(&self.pool)
                .await?;
                Ok(())
            }
            Some(id) => {
                if self.attachment_by_id(id).await?.is_none() {
                    return Err(RepoError::InvalidInput("封面附件不存在".to_string()));
                }
                let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id' LIMIT 1",
                    postmeta = self.postmeta,
                )))
                .bind(post_id)
                .fetch_optional(&self.pool)
                .await?;
                match existing {
                    Some(_) => {
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_thumbnail_id'",
                            postmeta = self.postmeta,
                        )))
                        .bind(id.to_string())
                        .bind(post_id)
                        .execute(&self.pool)
                        .await?;
                    }
                    None => {
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_thumbnail_id', ?)",
                            postmeta = self.postmeta,
                        )))
                        .bind(post_id)
                        .bind(id.to_string())
                        .execute(&self.pool)
                        .await?;
                    }
                }
                Ok(())
            }
        }
    }

    async fn list_post_meta(&self, post_id: i64) -> RepoResult<Vec<(String, String)>> {
        let rows = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(format!(
            "SELECT meta_key, meta_value FROM {postmeta} WHERE post_id = ? ORDER BY meta_key, meta_id",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn set_post_meta(&self, post_id: i64, key: &str, value: &str) -> RepoResult<()> {
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = ?",
            postmeta = self.postmeta,
        )))
        .bind(value)
        .bind(post_id)
        .bind(key)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, ?, ?)",
                postmeta = self.postmeta,
            )))
            .bind(post_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn delete_post_meta(&self, post_id: i64, key: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ? AND meta_key = ?",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn terms_for_post(&self, post_id: i64) -> RepoResult<Vec<TermSummary>> {
        let terms = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id = ?
              AND tt.taxonomy <> 'post_format'
            ORDER BY tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(terms)
    }

    async fn terms_for_posts(
        &self,
        post_ids: &[i64],
    ) -> RepoResult<HashMap<i64, Vec<TermSummary>>> {
        let mut map: HashMap<i64, Vec<TermSummary>> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"
            SELECT CAST(tr.object_id AS SIGNED) AS post_id, CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id IN ({placeholders})
              AND tt.taxonomy <> 'post_format'
            ORDER BY tr.object_id, tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        );
        let mut query = sqlx::query_as::<_, TermForPostRow>(sqlx::AssertSqlSafe(sql));
        for id in post_ids {
            query = query.bind(*id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        for row in rows {
            map.entry(row.post_id).or_default().push(TermSummary {
                id: row.id,
                name: row.name,
                slug: row.slug,
                taxonomy: row.taxonomy,
                description: row.description,
                parent_id: row.parent_id,
                count: row.count,
            });
        }
        Ok(map)
    }

    async fn post_format(&self, post_id: i64) -> RepoResult<Option<String>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT t.slug FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id = ? AND tt.taxonomy = 'post_format'
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let slug: String = row.try_get("slug")?;
        Ok(crate::post_format::slug_from_term(&slug).map(str::to_string))
    }

    async fn post_formats(&self, post_ids: &[i64]) -> RepoResult<HashMap<i64, String>> {
        let mut map: HashMap<i64, String> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(tr.object_id AS SIGNED) AS post_id, t.slug FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id IN ({placeholders}) AND tt.taxonomy = 'post_format'
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )));
        for id in post_ids {
            query = query.bind(*id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        for row in rows {
            let post_id: i64 = row.try_get("post_id")?;
            let slug: String = row.try_get("slug")?;
            if let Some(format) = crate::post_format::slug_from_term(&slug) {
                map.insert(post_id, format.to_string());
            }
        }
        Ok(map)
    }

    async fn set_post_format(&self, post_id: i64, format: &str) -> RepoResult<()> {
        let normalized = crate::post_format::normalize(format);
        let term_slug = crate::post_format::term_slug(&normalized);
        let mut tx = self.pool.begin().await?;
        // 先清掉该文章既有的格式关系；`standard` 到此为止
        // （对齐 `wp_set_post_terms( $id, '', 'post_format' )` 只删不加）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            DELETE FROM {term_relationships}
            WHERE object_id = ? AND term_taxonomy_id IN (
                SELECT term_taxonomy_id FROM {term_taxonomy} WHERE taxonomy = 'post_format'
            )
            "#,
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        if term_slug.is_empty() {
            tx.commit().await?;
            return Ok(());
        }
        // 术语按 slug 复用；不存在时按 slug 建出（名称落中文标签，WP 侧名称由过滤器覆盖）。
        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(tt.term_taxonomy_id AS SIGNED) AS term_taxonomy_id FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = 'post_format' AND t.slug = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&term_slug)
        .fetch_optional(&mut *tx)
        .await?;
        let term_taxonomy_id: i64 = match existing {
            Some(row) => row.try_get("term_taxonomy_id")?,
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {terms} (name, slug, term_group) VALUES (?, ?, 0)",
                    terms = self.terms,
                )))
                .bind(crate::post_format::label(&normalized))
                .bind(&term_slug)
                .execute(&mut *tx)
                .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"
                    INSERT INTO {term_taxonomy} (term_id, taxonomy, description, parent, count)
                    SELECT term_id, 'post_format', '', 0, 0 FROM {terms}
                    WHERE slug = ? ORDER BY term_id DESC LIMIT 1
                    "#,
                    term_taxonomy = self.term_taxonomy,
                    terms = self.terms,
                )))
                .bind(&term_slug)
                .execute(&mut *tx)
                .await?;
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"
                    SELECT CAST(tt.term_taxonomy_id AS SIGNED) AS term_taxonomy_id FROM {terms} t
                    JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
                    WHERE tt.taxonomy = 'post_format' AND t.slug = ?
                    LIMIT 1
                    "#,
                    terms = self.terms,
                    term_taxonomy = self.term_taxonomy,
                )))
                .bind(&term_slug)
                .fetch_one(&mut *tx)
                .await?;
                row.try_get("term_taxonomy_id")?
            }
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .bind(term_taxonomy_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn term_by_slug(&self, taxonomy: &str, slug: &str) -> RepoResult<Option<TermSummary>> {
        let slug = crate::util::normalize_path_slug(slug);
        let term = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = ? AND t.slug = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(taxonomy)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(term)
    }

    async fn list_posts_by_term(
        &self,
        term_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts} p
            JOIN {term_relationships} tr ON tr.object_id = p.ID
            WHERE tr.term_taxonomy_id = ?
              AND p.post_type = 'post' AND p.post_status = 'publish'
            ORDER BY p.post_date DESC, p.ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns_mysql(),
            posts = self.posts,
            term_relationships = self.term_relationships,
        )))
        .bind(term_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_term(&self, term_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts} p
            JOIN {term_relationships} tr ON tr.object_id = p.ID
            WHERE tr.term_taxonomy_id = ?
              AND p.post_type = 'post' AND p.post_status = 'publish'
            "#,
            posts = self.posts,
            term_relationships = self.term_relationships,
        )))
        .bind(term_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn comments_for_post(
        &self,
        post_id: i64,
        order: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentRow>> {
        let order_by = if order.eq_ignore_ascii_case("desc") {
            "ORDER BY comment_date DESC, comment_ID DESC"
        } else {
            "ORDER BY comment_date ASC, comment_ID ASC"
        };
        let comments = sqlx::query_as::<_, CommentRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(comment_ID AS SIGNED) AS id, CAST(comment_post_ID AS SIGNED) AS post_id, comment_author AS author,
                   CAST(comment_date AS CHAR) AS date, comment_content AS content, comment_approved AS approved,
                   comment_type, CAST(comment_parent AS SIGNED) AS parent_id, comment_author_email AS email
            FROM {comments}
            WHERE comment_post_ID = ? AND comment_approved = '1' AND comment_type = 'comment'
            {order_by}
            LIMIT ? OFFSET ?
            "#,
            comments = self.comments,
            order_by = order_by,
        )))
        .bind(post_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(comments)
    }

    async fn count_public_comments(&self, post_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total FROM {comments}
            WHERE comment_post_ID = ? AND comment_approved = '1' AND comment_type = 'comment'
            "#,
            comments = self.comments,
        )))
        .bind(post_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn create_comment(
        &self,
        request: &CommentWriteRequest,
        verdict: CommentVerdict,
    ) -> RepoResult<i64> {
        let now = chrono_now_string();
        let approved_flag = verdict.as_db_str();
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {comments} (
                comment_post_ID, comment_author, comment_author_email, comment_author_url,
                comment_author_IP, comment_agent, comment_date, comment_date_gmt,
                comment_content, comment_approved, comment_type, comment_parent, user_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'comment', ?, ?)
            "#,
            comments = self.comments,
        )))
        .bind(request.post_id)
        .bind(request.author.trim())
        .bind(request.email.as_deref().unwrap_or_default())
        .bind(request.url.as_deref().unwrap_or_default())
        .bind(request.comment_ip.as_deref().unwrap_or_default())
        .bind(request.agent.as_deref().unwrap_or_default())
        .bind(&now)
        .bind(&now)
        .bind(&request.content)
        .bind(approved_flag)
        .bind(request.parent_id)
        .bind(request.user_id)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT CAST(LAST_INSERT_ID() AS SIGNED) AS id")
            .fetch_one(&mut *tx)
            .await?;
        let comment_id: i64 = id_row.try_get("id")?;

        if verdict.counts_as_approved() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count + 1 WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(request.post_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(comment_id)
    }

    async fn comment_post_id(&self, comment_id: i64) -> RepoResult<Option<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(comment_post_ID AS SIGNED) AS post_id FROM {comments} WHERE comment_ID = ? LIMIT 1",
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.try_get::<i64, _>("post_id")).transpose()?)
    }

    async fn user_id_by_email(&self, email: &str) -> RepoResult<Option<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id FROM {users} WHERE user_email = ? LIMIT 1",
            users = self.users,
        )))
        .bind(email.trim())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.try_get::<i64, _>("id")).transpose()?)
    }

    async fn has_approved_comment_history(&self, author: &str, email: &str) -> RepoResult<bool> {
        let author = author.trim();
        let email = email.trim();
        if !email.is_empty() {
            if let Some(uid) = self.user_id_by_email(email).await? {
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"SELECT 1 FROM {comments} WHERE user_id = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
                    comments = self.comments,
                )))
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?;
                return Ok(row.is_some());
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"SELECT 1 FROM {comments} WHERE comment_author = ? AND comment_author_email = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
                comments = self.comments,
            )))
            .bind(author)
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(row.is_some());
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT 1 FROM {comments} WHERE comment_author = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
            comments = self.comments,
        )))
        .bind(author)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    async fn list_admin_comments(
        &self,
        approved: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentSummary>> {
        let approved_clause = comment_approved_clause(approved);
        let rows = sqlx::query_as::<_, CommentSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(c.comment_ID AS SIGNED) AS id, CAST(c.comment_post_ID AS SIGNED) AS post_id,
                   COALESCE(p.post_title, '') AS post_title, c.comment_author AS author,
                   CAST(c.comment_date AS CHAR) AS date, c.comment_content AS content,
                   c.comment_approved AS approved, c.comment_type AS comment_type
            FROM {comments} c
            LEFT JOIN {posts} p ON p.ID = c.comment_post_ID
            WHERE c.comment_type = 'comment'
            {approved}
            ORDER BY c.comment_date DESC, c.comment_ID DESC
            LIMIT ? OFFSET ?
            "#,
            comments = self.comments,
            posts = self.posts,
            approved = approved_clause,
        )))
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn count_admin_comments(&self, approved: Option<&str>) -> RepoResult<i64> {
        let approved_clause = comment_approved_clause(approved);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {comments} c
            WHERE c.comment_type = 'comment'
            {approved}
            "#,
            comments = self.comments,
            approved = approved_clause,
        )))
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn set_comment_status(&self, comment_id: i64, verdict: CommentVerdict) -> RepoResult<()> {
        let target = verdict.as_db_str();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(c.comment_post_ID AS SIGNED) AS post_id, c.comment_approved AS approved,
                   c.comment_type AS comment_type
            FROM {comments} c
            WHERE c.comment_ID = ?
            "#,
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let post_id: i64 = row.try_get("post_id")?;
        let current: String = row.try_get("approved")?;
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论审核".to_string()));
        }
        if current == target {
            return Ok(());
        }
        // 计数只跟「是否已批准」相关：spam / trash / 待审 之间互转不动 comment_count。
        let delta: i64 = match (current == "1", verdict.counts_as_approved()) {
            (false, true) => 1,
            (true, false) => -1,
            _ => 0,
        };

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {comments} SET comment_approved = ? WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(target)
        .bind(comment_id)
        .execute(&mut *tx)
        .await?;

        if delta != 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count + ? WHERE ID = ?",
                posts = self.posts
            )))
            .bind(delta)
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn update_comment(&self, comment_id: i64, author: &str, content: &str) -> RepoResult<()> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT comment_type AS comment_type FROM {comments} WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论编辑".to_string()));
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {comments} SET comment_author = ?, comment_content = ? WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(author.trim())
        .bind(content)
        .bind(comment_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_comment(&self, comment_id: i64) -> RepoResult<()> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT CAST(c.comment_post_ID AS SIGNED) AS post_id, c.comment_approved AS approved,
                      c.comment_type AS comment_type
               FROM {comments} c WHERE c.comment_ID = ?"#,
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let post_id: i64 = row.try_get("post_id")?;
        let approved: String = row.try_get("approved")?;
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论删除".to_string()));
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(comment_id)
        .execute(&mut *tx)
        .await?;

        if approved == "1" {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count - 1 WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn comment_admin_by_id(&self, comment_id: i64) -> RepoResult<Option<CommentSummary>> {
        let row = sqlx::query_as::<_, CommentSummary>(sqlx::AssertSqlSafe(format!(
            r#"SELECT CAST(c.comment_ID AS SIGNED) AS id, CAST(c.comment_post_ID AS SIGNED) AS post_id,
                      COALESCE(p.post_title, '') AS post_title, c.comment_author AS author,
                      CAST(c.comment_date AS CHAR) AS date, c.comment_content AS content,
                      c.comment_approved AS approved, c.comment_type AS comment_type
               FROM {comments} c
               LEFT JOIN {posts} p ON p.ID = c.comment_post_ID
               WHERE c.comment_ID = ? AND c.comment_type = 'comment'"#,
            comments = self.comments,
            posts = self.posts,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn comment_notify_targets(
        &self,
        post_id: i64,
        comment_id: i64,
    ) -> RepoResult<CommentNotifyTargets> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COALESCE(u.user_email, '') AS post_author_email,
                   COALESCE(pc.comment_author_email, '') AS parent_author_email,
                   COALESCE(c.comment_author_email, '') AS commenter_email,
                   CAST(c.comment_parent AS SIGNED) AS comment_parent
            FROM {comments} c
            JOIN {posts} p ON p.ID = c.comment_post_ID
            LEFT JOIN {users} u ON u.ID = p.post_author
            LEFT JOIN {comments} pc ON pc.comment_ID = c.comment_parent
            WHERE c.comment_ID = ? AND c.comment_post_ID = ?
            LIMIT 1
            "#,
            comments = self.comments,
            posts = self.posts,
            users = self.users,
        )))
        .bind(comment_id)
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(CommentNotifyTargets::default());
        };
        Ok(CommentNotifyTargets {
            post_author_email: row.try_get("post_author_email")?,
            parent_author_email: row.try_get("parent_author_email")?,
            commenter_email: row.try_get("commenter_email")?,
            comment_parent: row.try_get("comment_parent")?,
        })
    }
    async fn attachment_by_id(&self, attachment_id: i64) -> RepoResult<Option<AttachmentSummary>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            WHERE p.ID = ? AND p.post_type = 'attachment'
            LIMIT 1
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => Ok(Some(AttachmentSummary {
                id: row.try_get("id")?,
                title: row.try_get("title")?,
                slug: row.try_get("slug")?,
                mime_type: row.try_get("mime_type")?,
                parent_id: row.try_get("parent_id")?,
                file_path: row.try_get("file_path")?,
                alt: row.try_get("alt")?,
            })),
            None => Ok(None),
        }
    }

    async fn attachment_record_by_id(
        &self,
        attachment_id: i64,
    ) -> RepoResult<Option<AttachmentRecord>> {
        let sql = format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt,
                   CAST(p.post_date AS CHAR) AS date,
                   COALESCE(meta.meta_value, '') AS metadata
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            LEFT JOIN {postmeta} meta ON meta.post_id = p.ID AND meta.meta_key = '_wp_attachment_metadata'
            WHERE p.ID = ? AND p.post_type = 'attachment'
            LIMIT 1
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
        );
        let row = sqlx::query_as::<_, AttachmentRecord>(sqlx::AssertSqlSafe(sql))
            .bind(attachment_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    async fn thumbnail_for_post(&self, post_id: i64) -> RepoResult<Option<AttachmentSummary>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT meta_value FROM {postmeta}
            WHERE post_id = ? AND meta_key = '_thumbnail_id'
            LIMIT 1
            "#,
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let thumbnail_id: i64 = row.try_get::<String, _>("meta_value")?.parse().unwrap_or(0);
        if thumbnail_id <= 0 {
            return Ok(None);
        }
        self.attachment_by_id(thumbnail_id).await
    }

    async fn thumbnails_for_posts(
        &self,
        post_ids: &[i64],
    ) -> RepoResult<HashMap<i64, Option<AttachmentSummary>>> {
        let mut map: HashMap<i64, Option<AttachmentSummary>> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let meta_sql = format!(
            r#"
            SELECT CAST(post_id AS SIGNED) AS post_id, meta_value FROM {postmeta}
            WHERE post_id IN ({placeholders}) AND meta_key = '_thumbnail_id'
            "#,
            postmeta = self.postmeta,
        );
        let mut meta_query = sqlx::query(sqlx::AssertSqlSafe(meta_sql));
        for id in post_ids {
            meta_query = meta_query.bind(*id);
        }
        let meta_rows = meta_query.fetch_all(&self.pool).await?;

        let mut thumb_by_post: HashMap<i64, i64> = HashMap::new();
        let mut attach_ids: Vec<i64> = Vec::new();
        for row in meta_rows {
            let post_id: i64 = row.try_get("post_id")?;
            let thumb: i64 = row.try_get::<String, _>("meta_value")?.parse().unwrap_or(0);
            if thumb > 0 {
                thumb_by_post.insert(post_id, thumb);
                if !attach_ids.contains(&thumb) {
                    attach_ids.push(thumb);
                }
            }
        }

        let mut attach_map: HashMap<i64, AttachmentSummary> = HashMap::new();
        if !attach_ids.is_empty() {
            let aplaceholders = attach_ids
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(", ");
            let a_sql = format!(
                r#"
                SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                       p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                       COALESCE(att.meta_value, '') AS file_path, COALESCE(alt.meta_value, '') AS alt
                FROM {posts} p
                LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
                LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
                WHERE p.ID IN ({aplaceholders}) AND p.post_type = 'attachment'
                "#,
                posts = self.posts,
                postmeta = self.postmeta,
            );
            let mut attach_query = sqlx::query(sqlx::AssertSqlSafe(a_sql));
            for id in &attach_ids {
                attach_query = attach_query.bind(*id);
            }
            let rows = attach_query.fetch_all(&self.pool).await?;
            for row in rows {
                let summary = AttachmentSummary {
                    id: row.try_get("id")?,
                    title: row.try_get("title")?,
                    slug: row.try_get("slug")?,
                    mime_type: row.try_get("mime_type")?,
                    parent_id: row.try_get("parent_id")?,
                    file_path: row.try_get("file_path")?,
                    alt: row.try_get("alt")?,
                };
                attach_map.insert(summary.id, summary);
            }
        }

        for post_id in post_ids {
            let thumb = thumb_by_post
                .get(post_id)
                .and_then(|tid| attach_map.get(tid))
                .cloned();
            map.insert(*post_id, thumb);
        }
        Ok(map)
    }

    async fn list_attachments(
        &self,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AttachmentRecord>> {
        let like = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", escape_like(q)));
        let where_clause = if like.is_some() {
            "WHERE p.post_type = 'attachment' AND (p.post_title LIKE ? ESCAPE '!' OR p.post_name LIKE ? ESCAPE '!' OR COALESCE(att.meta_value, '') LIKE ? ESCAPE '!')"
        } else {
            "WHERE p.post_type = 'attachment'"
        };
        let sql = format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt,
                   CAST(p.post_date AS CHAR) AS date,
                   COALESCE(meta.meta_value, '') AS metadata
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            LEFT JOIN {postmeta} meta ON meta.post_id = p.ID AND meta.meta_key = '_wp_attachment_metadata'
            {where_clause}
            ORDER BY p.post_date DESC, p.ID DESC
            LIMIT ? OFFSET ?
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
            where_clause = where_clause,
        );
        let mut sql_query = sqlx::query_as::<_, AttachmentRecord>(sqlx::AssertSqlSafe(sql));
        if let Some(like) = &like {
            sql_query = sql_query.bind(like).bind(like).bind(like);
        }
        sql_query = sql_query.bind(limit).bind(offset);
        let rows = sql_query.fetch_all(&self.pool).await?;
        Ok(rows)
    }

    async fn count_attachments(&self, query: Option<&str>) -> RepoResult<i64> {
        let like = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", escape_like(q)));
        let where_clause = if like.is_some() {
            "WHERE p.post_type = 'attachment' AND (p.post_title LIKE ? ESCAPE '!' OR p.post_name LIKE ? ESCAPE '!' OR COALESCE(att.meta_value, '') LIKE ? ESCAPE '!')"
        } else {
            "WHERE p.post_type = 'attachment'"
        };
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            {where_clause}
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
            where_clause = where_clause,
        );
        let mut sql_query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(like) = &like {
            sql_query = sql_query.bind(like).bind(like).bind(like);
        }
        let row = sql_query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn delete_attachment(&self, attachment_id: i64) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id = ?",
            term_relationships = self.term_relationships,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_post_ID = ?",
            comments = self.comments,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        // 对齐 WP `wp_delete_attachment()`：清掉别处指向该附件的 `_thumbnail_id`，
        // 否则文章封面会留下悬空引用，渲染时静默丢图。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE meta_key = '_thumbnail_id' AND meta_value = ?",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ?",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE ID = ? AND post_type = 'attachment'",
            posts = self.posts,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn create_attachment(&self, request: &AttachmentWriteRequest) -> RepoResult<i64> {
        if request.parent_id > 0 && self.get_post_by_id(request.parent_id).await?.is_none() {
            return Err(RepoError::InvalidInput("附件归属文章不存在".to_string()));
        }
        let now = chrono_now_string();
        let guid = format!("/wp-content/uploads/{}", request.file_path);
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt,
                post_status, comment_status, ping_status, post_password, post_name, to_ping, pinged,
                post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order,
                post_type, post_mime_type, comment_count
            ) VALUES (?, ?, ?, '', ?, '', 'inherit', 'closed', 'closed', '', ?, '', '', ?, ?, '', ?, ?, 0, 'attachment', ?, 0)
            "#,
            posts = self.posts,
        )))
        .bind(request.author_id)
        .bind(&now)
        .bind(&now)
        .bind(&request.title)
        .bind(&request.slug)
        .bind(&now)
        .bind(&now)
        .bind(request.parent_id)
        .bind(&guid)
        .bind(&request.mime_type)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT CAST(LAST_INSERT_ID() AS SIGNED) AS id")
            .fetch_one(&mut *tx)
            .await?;
        let attachment_id: i64 = id_row.try_get("id")?;
        let metas = [
            ("_wp_attached_file", request.file_path.as_str()),
            ("_wp_attachment_image_alt", request.alt.as_str()),
            ("_wp_attachment_metadata", request.metadata_json.as_str()),
        ];
        for (key, value) in metas {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, ?, ?)",
                postmeta = self.postmeta,
            )))
            .bind(attachment_id)
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(attachment_id)
    }

    async fn update_attachment(
        &self,
        attachment_id: i64,
        request: &AttachmentUpdateRequest,
    ) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        if request.parent_id > 0 && self.get_post_by_id(request.parent_id).await?.is_none() {
            return Err(RepoError::InvalidInput("附件归属文章不存在".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_parent = ?, post_modified = ?, post_modified_gmt = ?
            WHERE ID = ? AND post_type = 'attachment'
            "#,
            posts = self.posts,
        )))
        .bind(&request.title)
        .bind(request.parent_id)
        .bind(&now)
        .bind(&now)
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;

        let existing_alt = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_wp_attachment_image_alt' LIMIT 1",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&mut *tx)
        .await?;
        match existing_alt {
            Some(_) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_wp_attachment_image_alt'",
                    postmeta = self.postmeta,
                )))
                .bind(&request.alt)
                .bind(attachment_id)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_wp_attachment_image_alt', ?)",
                    postmeta = self.postmeta,
                )))
                .bind(attachment_id)
                .bind(&request.alt)
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        Ok(())
    }

    /// 回写 `_wp_attachment_metadata`（G-18 图片旋转后宽高、文件大小与派生档会变化）。
    async fn update_attachment_metadata(
        &self,
        attachment_id: i64,
        metadata_json: &str,
    ) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_modified = ?, post_modified_gmt = ?
            WHERE ID = ? AND post_type = 'attachment'
            "#,
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;

        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_wp_attachment_metadata' LIMIT 1",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(_) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_wp_attachment_metadata'",
                    postmeta = self.postmeta,
                )))
                .bind(metadata_json)
                .bind(attachment_id)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_wp_attachment_metadata', ?)",
                    postmeta = self.postmeta,
                )))
                .bind(attachment_id)
                .bind(metadata_json)
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        Ok(())
    }
    async fn list_expired_trash_ids(&self, days: i64) -> RepoResult<Vec<i64>> {
        let cutoff = utc_datetime_days_ago(days);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS ID FROM {posts} WHERE post_status = 'trash' AND post_modified_gmt < ? \
             AND post_modified_gmt > '1971-01-01 00:00:00' ORDER BY ID",
            posts = self.posts,
        )))
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("ID")?;
            ids.push(id);
        }
        Ok(ids)
    }

    async fn delete_expired_junk_comments(&self, days: i64) -> RepoResult<i64> {
        let cutoff = utc_datetime_days_ago(days);
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_approved IN ('spam', 'trash') AND comment_date_gmt < ? \
             AND comment_date_gmt > '1971-01-01 00:00:00'",
            comments = self.comments,
        )))
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }
}

#[async_trait]
impl Repo for SqliteRepo {
    async fn schema_version(&self) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(version), 0) AS version FROM {table}",
            table = self.schema_version,
        )))
        .fetch_one(&self.pool)
        .await?;
        let version: i64 = row.try_get("version")?;
        Ok(version)
    }

    async fn migrate_schema(&self) -> RepoResult<i64> {
        sqlx::query(sqlx::AssertSqlSafe(
            migrations::sqlite_create_version_table_sql(&self.schema_version),
        ))
        .execute(&self.pool)
        .await?;
        let current = self.schema_version().await?;
        // 前向迁移占位：当前注册计划为空；后续版本 DDL 按后端在此循环内追加。
        for _ in migrations::pending_versions(current, CURRENT_SCHEMA_VERSION) {}
        if current < CURRENT_SCHEMA_VERSION {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} (version) VALUES (?)",
                table = self.schema_version,
            )))
            .bind(CURRENT_SCHEMA_VERSION)
            .execute(&self.pool)
            .await?;
        }
        Ok(CURRENT_SCHEMA_VERSION)
    }

    async fn site_options(&self) -> RepoResult<SiteOptions> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT option_name, option_value FROM {options}",
            options = self.options,
        )))
        .fetch_all(&self.pool)
        .await?;

        let mut map = std::collections::HashMap::new();
        for row in rows {
            let name: String = row.try_get("option_name")?;
            let value: String = row.try_get("option_value")?;
            map.insert(name, value);
        }

        Ok(options_from_map(&map))
    }

    async fn save_site_settings(&self, request: &SettingsWriteRequest) -> RepoResult<()> {
        let posts_per_page = request.posts_per_page.max(1);
        let comments_per_page = request.comments_per_page.max(1);
        let thread_comments_depth = request.thread_comments_depth.max(1);
        let comment_order = normalize_comment_order(&request.comment_order);
        let show_on_front = normalize_show_on_front(&request.show_on_front);
        let category_base = normalize_base(&request.category_base, "category");
        let tag_base = normalize_base(&request.tag_base, "tag");
        let timezone_string = request.timezone_string.trim().to_string();
        let gmt_offset = request.gmt_offset;

        let mut tx = self.pool.begin().await?;
        let settings = [
            ("blogname", request.title.clone()),
            ("blogdescription", request.tagline.clone()),
            ("home", request.home.trim_matches('/').to_string()),
            ("siteurl", request.site_url.trim_matches('/').to_string()),
            ("posts_per_page", posts_per_page.to_string()),
            ("permalink_structure", request.permalink_structure.clone()),
            ("category_base", category_base),
            ("tag_base", tag_base),
            ("timezone_string", timezone_string),
            ("gmt_offset", gmt_offset.to_string()),
            ("date_format", request.date_format.clone()),
            ("time_format", request.time_format.clone()),
            ("comments_per_page", comments_per_page.to_string()),
            ("comment_order", comment_order),
            (
                "thread_comments",
                if request.thread_comments {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            ("thread_comments_depth", thread_comments_depth.to_string()),
            ("show_on_front", show_on_front),
            ("page_on_front", request.page_on_front.max(0).to_string()),
            ("page_for_posts", request.page_for_posts.max(0).to_string()),
            (
                "upload_mimes",
                normalize_upload_mimes(&request.allowed_upload_mimes),
            ),
            (
                "comment_moderation",
                if request.comment_moderation {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "comment_previously_approved",
                if request.comment_previously_approved {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "moderation_keys",
                request.moderation_keys.trim().to_string(),
            ),
            (
                "comment_max_links",
                request.comment_max_links.max(0).to_string(),
            ),
            (
                "disallowed_keys",
                request.disallowed_keys.trim().to_string(),
            ),
            (
                "comments_notify",
                if request.comments_notify {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "moderation_notify",
                if request.moderation_notify {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "show_avatars",
                if request.show_avatars {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "avatar_default",
                crate::util::normalize_avatar_default(&request.avatar_default),
            ),
            ("admin_email", request.admin_email.trim().to_string()),
            (
                "default_category",
                request.default_category.max(0).to_string(),
            ),
            (
                "wp_page_for_privacy_policy",
                request.page_for_privacy_policy.max(0).to_string(),
            ),
            (
                "blog_public",
                if request.blog_public {
                    "1".to_string()
                } else {
                    "0".to_string()
                },
            ),
            (
                "default_comment_status",
                normalize_comment_status(&request.default_comment_status),
            ),
            (
                "thumbnail_size_w",
                request.thumbnail_size_w.max(0).to_string(),
            ),
            (
                "thumbnail_size_h",
                request.thumbnail_size_h.max(0).to_string(),
            ),
            ("medium_size_w", request.medium_size_w.max(0).to_string()),
            ("medium_size_h", request.medium_size_h.max(0).to_string()),
            ("large_size_w", request.large_size_w.max(0).to_string()),
            ("large_size_h", request.large_size_h.max(0).to_string()),
        ];

        for (name, value) in settings {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"
                INSERT INTO {options} (option_name, option_value, autoload) VALUES (?, ?, 'yes')
                ON CONFLICT(option_name) DO UPDATE SET option_value = excluded.option_value
                "#,
                options = self.options,
            )))
            .bind(name)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn list_posts(&self, limit: i64, offset: i64) -> RepoResult<Vec<PostRow>> {
        let sticky = self.sticky_post_ids().await?;
        let (order, sticky_binds) = if sticky.is_empty() {
            ("ORDER BY post_date DESC, ID DESC".to_string(), Vec::new())
        } else {
            let placeholders = sticky.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            (
                format!(
                    "ORDER BY CASE WHEN ID IN ({placeholders}) THEN 0 ELSE 1 END, post_date DESC, ID DESC"
                ),
                sticky,
            )
        };
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
            {order}
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
            order = order,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql));
        for id in &sticky_binds {
            query = query.bind(*id);
        }
        query = query.bind(limit).bind(offset);
        let posts = query.fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_published_posts(&self) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {posts} WHERE post_type = 'post' AND post_status = 'publish'",
            posts = self.posts,
        )))
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn get_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'post' AND post_status = 'publish'
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn get_page_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'page' AND post_status = 'publish'
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn list_pages(&self) -> RepoResult<Vec<PostRow>> {
        let pages = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'page' AND post_status = 'publish'
            ORDER BY post_parent ASC, menu_order ASC, ID ASC
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .fetch_all(&self.pool)
        .await?;
        Ok(pages)
    }

    async fn author_display_meta(&self, user_id: i64) -> RepoResult<HashMap<String, String>> {
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_key, meta_value FROM {usermeta} WHERE user_id = ?",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await;
        let rows = match result {
            Ok(rows) => rows,
            Err(err) if is_unknown_table_error(&err) => return Ok(HashMap::new()),
            Err(err) => return Err(RepoError::from(err)),
        };
        let mut meta = HashMap::new();
        for row in rows {
            let key: String = row.try_get("meta_key")?;
            let value: String = row.try_get("meta_value")?;
            meta.insert(key, value);
        }
        Ok(meta)
    }

    async fn author(&self, author_id: i64) -> RepoResult<Author> {
        let row = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE ID = ?",
            users = self.users,
        )))
        .bind(author_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(Author {
                id: author_id,
                display_name: "未命名作者".to_string(),
                nicename: String::new(),
            });
        };
        let meta = self.author_display_meta(row.id).await?;
        let display = resolve_author_display(
            &row.display_name,
            meta.get("nickname").map(String::as_str).unwrap_or_default(),
            meta.get("first_name")
                .map(String::as_str)
                .unwrap_or_default(),
            meta.get("last_name")
                .map(String::as_str)
                .unwrap_or_default(),
            &row.user_login,
        );
        Ok(Author {
            id: row.id,
            display_name: display,
            nicename: row.user_nicename.clone(),
        })
    }

    async fn authors_by_ids(&self, author_ids: &[i64]) -> RepoResult<HashMap<i64, Author>> {
        let mut map = HashMap::new();
        if author_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = author_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let users_sql = format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE ID IN ({placeholders})",
            users = self.users,
        );
        let mut user_query = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(users_sql));
        for id in author_ids {
            user_query = user_query.bind(*id);
        }
        let users = user_query.fetch_all(&self.pool).await?;

        let meta_sql = format!(
            "SELECT CAST(user_id AS SIGNED) AS user_id, meta_key, meta_value FROM {usermeta} WHERE user_id IN ({placeholders})",
            usermeta = self.usermeta,
        );
        let mut meta_query = sqlx::query(sqlx::AssertSqlSafe(meta_sql));
        for id in author_ids {
            meta_query = meta_query.bind(*id);
        }
        let meta_rows = match meta_query.fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(err) if is_unknown_table_error(&err) => Vec::new(),
            Err(err) => return Err(RepoError::from(err)),
        };
        let mut meta_by_user: HashMap<i64, HashMap<String, String>> = HashMap::new();
        for row in meta_rows {
            let uid: i64 = row.try_get("user_id")?;
            let key: String = row.try_get("meta_key")?;
            let value: String = row.try_get("meta_value")?;
            meta_by_user.entry(uid).or_default().insert(key, value);
        }

        for row in users {
            let meta = meta_by_user.get(&row.id);
            let display = resolve_author_display(
                &row.display_name,
                meta.and_then(|m| m.get("nickname"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                meta.and_then(|m| m.get("first_name"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                meta.and_then(|m| m.get("last_name"))
                    .map(String::as_str)
                    .unwrap_or_default(),
                &row.user_login,
            );
            map.insert(
                row.id,
                Author {
                    id: row.id,
                    display_name: display,
                    nicename: row.user_nicename.clone(),
                },
            );
        }
        for id in author_ids {
            map.entry(*id).or_insert_with(|| Author {
                id: *id,
                display_name: "未命名作者".to_string(),
                nicename: String::new(),
            });
        }
        Ok(map)
    }

    async fn author_by_nicename(&self, nicename: &str) -> RepoResult<Option<Author>> {
        let row = sqlx::query_as::<_, UserNameRow>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, display_name, user_login, user_nicename FROM {users} WHERE user_nicename = ? LIMIT 1",
            users = self.users,
        )))
        .bind(nicename)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let meta = self.author_display_meta(row.id).await?;
        let display = resolve_author_display(
            &row.display_name,
            meta.get("nickname").map(String::as_str).unwrap_or_default(),
            meta.get("first_name")
                .map(String::as_str)
                .unwrap_or_default(),
            meta.get("last_name")
                .map(String::as_str)
                .unwrap_or_default(),
            &row.user_login,
        );
        Ok(Some(Author {
            id: row.id,
            display_name: display,
            nicename: row.user_nicename.clone(),
        }))
    }

    async fn admin_credentials_by_login(&self, login: &str) -> RepoResult<Option<AdminCredential>> {
        let row = sqlx::query_as::<_, AdminCredential>(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, display_name, user_pass FROM {users} WHERE user_login = ? LIMIT 1",
            users = self.users,
        )))
        .bind(login)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn user_capabilities_meta(&self, user_id: i64) -> RepoResult<Option<String>> {
        let meta_key = capabilities_meta_key(&self.usermeta);
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_value FROM {usermeta} WHERE user_id = ? AND meta_key = ? LIMIT 1",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .bind(meta_key)
        .fetch_optional(&self.pool)
        .await;

        let row = match result {
            Ok(row) => row,
            Err(err) if is_unknown_table_error(&err) => return Ok(None),
            Err(err) => return Err(RepoError::from(err)),
        };

        Ok(row
            .map(|row| row.try_get::<String, _>("meta_value"))
            .transpose()?)
    }

    async fn update_user_password_hash(&self, user_id: i64, password_hash: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {users} SET user_pass = ? WHERE ID = ?",
            users = self.users,
        )))
        .bind(password_hash)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_admin_users(&self) -> RepoResult<Vec<AdminUserView>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, user_email, display_name, user_nicename FROM {users} ORDER BY ID ASC",
            users = self.users,
        )))
        .fetch_all(&self.pool)
        .await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let roles = match self.user_capabilities_meta(id).await? {
                Some(meta) => wp_capability_roles(&meta),
                None => Vec::new(),
            };
            let meta = self.author_display_meta(id).await?;
            users.push(AdminUserView {
                id,
                user_login: row.try_get("user_login")?,
                user_email: row.try_get("user_email")?,
                display_name: row.try_get("display_name")?,
                user_nicename: row.try_get("user_nicename")?,
                roles,
                nickname: meta.get("nickname").cloned().unwrap_or_default(),
                first_name: meta.get("first_name").cloned().unwrap_or_default(),
                last_name: meta.get("last_name").cloned().unwrap_or_default(),
                description: meta.get("description").cloned().unwrap_or_default(),
            });
        }
        Ok(users)
    }
    async fn list_users_filtered(
        &self,
        filter: &AdminUserFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AdminUserView>> {
        let capabilities_key = capabilities_meta_key(&self.usermeta);
        let (clause, params) =
            admin_user_filter_clause(&self.users, &self.usermeta, &capabilities_key, filter);
        let sql = format!(
            "SELECT CAST(ID AS SIGNED) AS id, user_login, user_email, display_name, user_nicename FROM {users} {clause} ORDER BY ID ASC LIMIT ? OFFSET ?",
            users = self.users,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let rows = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let roles = match self.user_capabilities_meta(id).await? {
                Some(meta) => wp_capability_roles(&meta),
                None => Vec::new(),
            };
            let meta = self.author_display_meta(id).await?;
            users.push(AdminUserView {
                id,
                user_login: row.try_get("user_login")?,
                user_email: row.try_get("user_email")?,
                display_name: row.try_get("display_name")?,
                user_nicename: row.try_get("user_nicename")?,
                roles,
                nickname: meta.get("nickname").cloned().unwrap_or_default(),
                first_name: meta.get("first_name").cloned().unwrap_or_default(),
                last_name: meta.get("last_name").cloned().unwrap_or_default(),
                description: meta.get("description").cloned().unwrap_or_default(),
            });
        }
        Ok(users)
    }

    async fn count_users_filtered(&self, filter: &AdminUserFilter) -> RepoResult<i64> {
        let capabilities_key = capabilities_meta_key(&self.usermeta);
        let (clause, params) =
            admin_user_filter_clause(&self.users, &self.usermeta, &capabilities_key, filter);
        let sql = format!(
            "SELECT COUNT(*) AS total FROM {users} {clause}",
            users = self.users,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn delete_user(&self, user_id: i64, reassign_to: Option<i64>) -> RepoResult<()> {
        let count_sql = format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE ID = ?",
            users = self.users,
        );
        let existing = sqlx::query(sqlx::AssertSqlSafe(count_sql.clone()))
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?;
        let total: i64 = existing.try_get("total")?;
        if total == 0 {
            return Err(RepoError::NotFound("用户不存在".to_string()));
        }
        if let Some(target) = reassign_to {
            if target == user_id {
                return Err(RepoError::InvalidInput(
                    "不能把内容转移给被删除的用户".to_string(),
                ));
            }
            let target_row = sqlx::query(sqlx::AssertSqlSafe(count_sql))
                .bind(target)
                .fetch_one(&self.pool)
                .await?;
            let target_total: i64 = target_row.try_get("total")?;
            if target_total == 0 {
                return Err(RepoError::InvalidInput("接收内容的用户不存在".to_string()));
            }
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_author = ? WHERE post_author = ?",
            posts = self.posts,
        )))
        .bind(reassign_to.unwrap_or(0))
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        // 样例库可能缺 usermeta 表：缺表时跳过，不让删用户整体失败。
        if let Err(err) = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {usermeta} WHERE user_id = ?",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .execute(&mut *tx)
        .await
            && !is_unknown_table_error(&err)
        {
            return Err(err.into());
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {users} WHERE ID = ?",
            users = self.users,
        )))
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn admin_user_login_taken(&self, login: &str) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE user_login = ?",
            users = self.users,
        )))
        .bind(login)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total > 0)
    }

    async fn admin_user_email_taken(&self, email: &str) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {users} WHERE user_email = ?",
            users = self.users,
        )))
        .bind(email)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total > 0)
    }

    async fn create_admin_user(&self, input: &NewAdminUser) -> RepoResult<i64> {
        if self.admin_user_login_taken(&input.user_login).await? {
            return Err(RepoError::Conflict("登录名已存在".to_string()));
        }
        if self.admin_user_email_taken(&input.user_email).await? {
            return Err(RepoError::Conflict("邮箱已存在".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {users} (user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name)
            VALUES (?, ?, ?, ?, '', ?, ?)
            "#,
            users = self.users,
        )))
        .bind(&input.user_login)
        .bind(&input.password_hash)
        .bind(&input.user_login)
        .bind(&input.user_email)
        .bind(&now)
        .bind(&input.display_name)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT last_insert_rowid() AS id")
            .fetch_one(&mut *tx)
            .await?;
        let user_id: i64 = id_row.try_get("id")?;

        let capabilities = serialize_capabilities(&input.roles);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
            usermeta = self.usermeta,
        )))
        .bind(user_id)
        .bind(capabilities_meta_key(&self.usermeta))
        .bind(&capabilities)
        .execute(&mut *tx)
        .await?;

        if !input.display_name.is_empty() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, 'nickname', ?)",
                usermeta = self.usermeta,
            )))
            .bind(user_id)
            .bind(&input.display_name)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(user_id)
    }

    async fn update_admin_user(&self, id: i64, input: &AdminUserUpdate) -> RepoResult<bool> {
        let exists = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT ID FROM {users} WHERE ID = ?",
            users = self.users
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        if exists.is_none() {
            return Ok(false);
        }

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {users} SET display_name = ?, user_email = ? WHERE ID = ?",
            users = self.users,
        )))
        .bind(&input.display_name)
        .bind(&input.user_email)
        .bind(id)
        .execute(&self.pool)
        .await?;

        if let Some(roles) = &input.roles {
            let serialized = serialize_capabilities(roles);
            let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {usermeta} SET meta_value = ? WHERE user_id = ? AND meta_key = ?",
                usermeta = self.usermeta,
            )))
            .bind(&serialized)
            .bind(id)
            .bind(capabilities_meta_key(&self.usermeta))
            .execute(&self.pool)
            .await?;
            if updated.rows_affected() == 0 {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                    usermeta = self.usermeta,
                )))
                .bind(id)
                .bind(capabilities_meta_key(&self.usermeta))
                .bind(&serialized)
                .execute(&self.pool)
                .await?;
            }
        }

        self.upsert_user_meta(id, "nickname", &input.nickname)
            .await?;
        self.upsert_user_meta(id, "first_name", &input.first_name)
            .await?;
        self.upsert_user_meta(id, "last_name", &input.last_name)
            .await?;
        self.upsert_user_meta(id, "description", &input.description)
            .await?;

        if let Some(hash) = &input.password_hash {
            self.update_user_password_hash(id, hash).await?;
        }
        Ok(true)
    }
    async fn find_reset_user(&self, login_or_email: &str) -> RepoResult<Option<ResetUser>> {
        let row = sqlx::query_as::<_, ResetUser>(sqlx::AssertSqlSafe(format!(
            "SELECT ID AS id, user_login, user_email FROM {users} WHERE user_login = ? OR user_email = ? LIMIT 1",
            users = self.users,
        )))
        .bind(login_or_email)
        .bind(login_or_email)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn create_reset_token(
        &self,
        user_id: i64,
        token: &str,
        expires_at: i64,
    ) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {password_tokens} WHERE user_id = ?",
            password_tokens = self.password_tokens,
        )))
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {password_tokens} (token, user_id, expires_at) VALUES (?, ?, ?)",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .bind(user_id)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn take_reset_token(&self, token: &str) -> RepoResult<Option<ResetToken>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT token, user_id, expires_at FROM {password_tokens} WHERE token = ? LIMIT 1",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Some(ResetToken {
                token: row.try_get("token")?,
                user_id: row.try_get("user_id")?,
                expires_at: row.try_get("expires_at")?,
            }),
            None => None,
        })
    }

    async fn consume_reset_token(&self, token: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {password_tokens} WHERE token = ?",
            password_tokens = self.password_tokens,
        )))
        .bind(token)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 写入单条用户元数据：存在则更新，缺失则插入（昵称 / 名 / 姓 / 简介等）。
    async fn upsert_user_meta(&self, user_id: i64, key: &str, value: &str) -> RepoResult<()> {
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {usermeta} SET meta_value = ? WHERE user_id = ? AND meta_key = ?",
            usermeta = self.usermeta,
        )))
        .bind(value)
        .bind(user_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {usermeta} (user_id, meta_key, meta_value) VALUES (?, ?, ?)",
                usermeta = self.usermeta,
            )))
            .bind(user_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn list_posts_by_author(
        &self,
        author_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_author = ? AND post_type = 'post' AND post_status = 'publish'
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(author_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_author(&self, author_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS total FROM {posts} WHERE post_author = ? AND post_type = 'post' AND post_status = 'publish'",
            posts = self.posts,
        )))
        .bind(author_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn search_posts(
        &self,
        keyword: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let pattern = format!("%{}%", escape_like(keyword));
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND (post_title LIKE ? ESCAPE '!' OR post_excerpt LIKE ? ESCAPE '!' OR post_content LIKE ? ESCAPE '!')
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_search_posts(&self, keyword: &str) -> RepoResult<i64> {
        let pattern = format!("%{}%", escape_like(keyword));
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND (post_title LIKE ? ESCAPE '!' OR post_excerpt LIKE ? ESCAPE '!' OR post_content LIKE ? ESCAPE '!')
            "#,
            posts = self.posts,
        )))
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("total")?)
    }

    async fn list_posts_by_date_range(
        &self,
        from: &str,
        to: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND post_date >= ? AND post_date <= ?
            ORDER BY post_date DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(from)
        .bind(to)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_date_range(&self, from: &str, to: &str) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = 'post' AND post_status = 'publish'
              AND post_date >= ? AND post_date <= ?
            "#,
            posts = self.posts,
        )))
        .bind(from)
        .bind(to)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("total")?)
    }

    async fn get_private_post_by_slug(&self, slug: &str) -> RepoResult<Option<PostRow>> {
        let slug = crate::util::normalize_path_slug(slug);
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_name = ? AND post_type = 'post' AND post_status = 'private'
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn list_admin_posts(
        &self,
        post_type: &str,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let status_clause = post_status_clause(status);
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = ?
            {status}
            ORDER BY post_modified DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
            status = status_clause,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql)).bind(post_type);
        if let Some(status) = status {
            query = query.bind(status);
        }
        let posts = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_admin_posts(&self, post_type: &str, status: Option<&str>) -> RepoResult<i64> {
        let status_clause = post_status_clause(status);
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            WHERE post_type = ?
            {status}
            "#,
            posts = self.posts,
            status = status_clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(post_type);
        if let Some(status) = status {
            query = query.bind(status);
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn list_admin_posts_filtered(
        &self,
        filter: &AdminPostFilter,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let (clause, params) =
            admin_post_filter_clause(&self.posts, &self.term_relationships, filter);
        let sql = format!(
            r#"
            SELECT {columns}
            FROM {posts}
            {clause}
            ORDER BY post_modified DESC, ID DESC
            LIMIT ? OFFSET ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
            clause = clause,
        );
        let mut query = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let posts = query.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        Ok(posts)
    }

    async fn count_admin_posts_filtered(&self, filter: &AdminPostFilter) -> RepoResult<i64> {
        let (clause, params) =
            admin_post_filter_clause(&self.posts, &self.term_relationships, filter);
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts}
            {clause}
            "#,
            posts = self.posts,
            clause = clause,
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for param in params {
            query = match param {
                AdminFilterParam::Text(value) => query.bind(value),
                AdminFilterParam::Int(value) => query.bind(value),
            };
        }
        let row = query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn get_post_by_id(&self, post_id: i64) -> RepoResult<Option<PostRow>> {
        let post = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE ID = ?
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(post)
    }

    async fn upsert_post(&self, request: &PostWriteRequest) -> RepoResult<i64> {
        let now = chrono_now_string();
        let author_id = request.author_id.unwrap_or(1);
        let comment_status = if request.comment_status.is_empty() {
            "open".to_string()
        } else {
            request.comment_status.clone()
        };
        let mut status = normalize_post_status(&request.status);
        // 定时发布：按站点本地时间录入、入库换算成 UTC；时刻已过则直接落为 publish。
        let mut post_date = now.clone();
        if status == "future" {
            let offset_minutes = site_time::offset_minutes(self.site_options().await?.gmt_offset);
            if let Some(utc) =
                resolve_scheduled_utc(request.scheduled_at.as_deref(), offset_minutes)?
            {
                if utc.as_str() <= now.as_str() {
                    status = "publish".to_string();
                }
                post_date = utc;
            }
        }
        let post_type = normalize_post_type(&request.post_type);
        let parent_id = request.parent_id.unwrap_or(0).max(0);
        let menu_order = request.menu_order.unwrap_or(0);
        let slug = self
            .unique_post_slug(&post_type, &request.slug, &request.title, 0)
            .await?;

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_content, post_title, post_excerpt,
                post_status, comment_status, post_name, post_modified, post_type, comment_count,
                post_parent, menu_order, post_mime_type, post_password
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, '', ?)
            "#,
            posts = self.posts,
        )))
        .bind(author_id)
        .bind(&post_date)
        .bind(&request.content)
        .bind(&request.title)
        .bind(&request.excerpt)
        .bind(&status)
        .bind(&comment_status)
        .bind(&slug)
        .bind(&now)
        .bind(&post_type)
        .bind(parent_id)
        .bind(menu_order)
        .bind(request.password.clone().unwrap_or_default())
        .execute(&mut *tx)
        .await?;

        let id = sqlx::query("SELECT last_insert_rowid() AS id")
            .fetch_one(&mut *tx)
            .await?;
        let post_id: i64 = id.try_get("id")?;

        for term_id in &request.terms {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
                term_relationships = self.term_relationships,
            )))
            .bind(post_id)
            .bind(term_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.set_thumbnail(post_id, request.thumbnail_id).await?;
        // 文章格式（G-21）：`None` = 未提交（保留既有格式）。
        if let Some(format) = request.format.as_deref() {
            self.set_post_format(post_id, format).await?;
        }
        self.recompute_term_counts().await?;
        Ok(post_id)
    }

    async fn post_password(&self, post_id: i64) -> RepoResult<String> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT post_password FROM {posts} WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(String::new());
        };
        let password: Option<String> = row.try_get("post_password")?;
        Ok(password.unwrap_or_default())
    }

    async fn protected_post_ids(&self, ids: &[i64]) -> RepoResult<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS ID FROM {posts} WHERE post_password <> '' AND ID IN ({placeholders})",
            posts = self.posts,
        )));
        for id in ids {
            query = query.bind(id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        let mut protected = Vec::with_capacity(rows.len());
        for row in rows {
            protected.push(row.try_get::<i64, _>("ID")?);
        }
        Ok(protected)
    }

    async fn update_post(&self, post_id: i64, request: &PostWriteRequest) -> RepoResult<()> {
        let existing = match self.get_post_by_id(post_id).await? {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到文章".to_string())),
        };
        let now = chrono_now_string();
        let mut status = normalize_post_status(&request.status);
        // 定时发布：提交了本地时刻即换算成 UTC 重排期；未提交且原状态已是 future 时沿用原时刻，
        // 换算结果已不晚于当前时刻则直接落为 publish（对齐 WP 按日期判定状态的思路）。
        let mut scheduled_date: Option<String> = None;
        if status == "future" {
            let offset_minutes = site_time::offset_minutes(self.site_options().await?.gmt_offset);
            let resolved = resolve_scheduled_utc(request.scheduled_at.as_deref(), offset_minutes)?;
            let utc = match resolved {
                Some(value) => value,
                None if existing.status == "future" => existing.date.clone(),
                None => {
                    return Err(RepoError::InvalidInput(
                        "定时发布需填写发布日期".to_string(),
                    ));
                }
            };
            if utc.as_str() <= now.as_str() {
                status = "publish".to_string();
            }
            scheduled_date = Some(utc);
        }
        let post_type = normalize_post_type(&request.post_type);
        let slug = self
            .unique_post_slug(&post_type, &request.slug, &request.title, post_id)
            .await?;
        let comment_status = if request.comment_status.is_empty() {
            "open".to_string()
        } else {
            request.comment_status.clone()
        };
        let mut tx = self.pool.begin().await?;

        // 覆盖前把当前内容存为修订快照（post_type='revision'，post_parent 指向主文章）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title,
                post_excerpt, post_status, comment_status, post_name,
                post_modified, post_modified_gmt, post_type,
                to_ping, pinged, post_content_filtered,
                comment_count, post_parent, menu_order, post_mime_type
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'revision', '', '', '', ?, ?, ?, '')
            "#,
            posts = self.posts,
        )))
        .bind(existing.author_id)
        .bind(&existing.date)
        .bind(&existing.date)
        .bind(&existing.content)
        .bind(&existing.title)
        .bind(&existing.excerpt)
        .bind(&existing.status)
        .bind(&existing.comment_status)
        .bind(&existing.slug)
        .bind(&existing.modified)
        .bind(&existing.modified)
        .bind(existing.comment_count)
        .bind(post_id)
        .bind(existing.menu_order)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_content = ?, post_excerpt = ?, post_name = ?,
                post_status = ?, post_type = ?, comment_status = ?,
                post_password = COALESCE(?, post_password), post_modified = ?
            WHERE ID = ?
            "#,
            posts = self.posts,
        )))
        .bind(&request.title)
        .bind(&request.content)
        .bind(&request.excerpt)
        .bind(&slug)
        .bind(&status)
        .bind(&post_type)
        .bind(&comment_status)
        .bind(&request.password)
        .bind(&now)
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        // 定时发布：把重排后的 UTC 时刻写回 post_date / post_date_gmt（普通更新不动发布日期）。
        if let Some(date) = scheduled_date.as_deref() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET post_date = ?, post_date_gmt = ? WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(date)
            .bind(date)
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            DELETE FROM {term_relationships}
            WHERE object_id = ? AND term_taxonomy_id NOT IN (
                SELECT term_taxonomy_id FROM {term_taxonomy} WHERE taxonomy = 'post_format'
            )
            "#,
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        for term_id in &request.terms {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
                term_relationships = self.term_relationships,
            )))
            .bind(post_id)
            .bind(term_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.set_thumbnail(post_id, request.thumbnail_id).await?;
        // 文章格式（G-21）：`None` = 未提交（保留既有格式，关系已在上面按 taxonomy 保住）。
        if let Some(format) = request.format.as_deref() {
            self.set_post_format(post_id, format).await?;
        }
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn list_revisions(&self, parent_id: i64) -> RepoResult<Vec<PostRow>> {
        let rows = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {columns}
            FROM {posts}
            WHERE post_type = 'revision' AND post_parent = ?
            ORDER BY post_modified DESC, ID DESC
            "#,
            columns = post_select_columns(),
            posts = self.posts,
        )))
        .bind(parent_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn restore_revision(&self, post_id: i64, rev_id: i64) -> RepoResult<()> {
        let existing = match self.get_post_by_id(post_id).await? {
            Some(row) if row.post_type != "revision" => row,
            Some(_) => return Err(RepoError::NotFound("未找到文章".to_string())),
            None => return Err(RepoError::NotFound("未找到文章".to_string())),
        };
        let revision = match self.get_post_by_id(rev_id).await? {
            Some(row) if row.post_type == "revision" && row.parent_id == post_id => row,
            Some(_) => {
                return Err(RepoError::InvalidInput(
                    "该修订记录不属于当前文章".to_string(),
                ));
            }
            None => return Err(RepoError::NotFound("未找到修订记录".to_string())),
        };
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        // 还原前把当前版本存为修订快照（保留回退点，与 update_post 留档口径一致）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title,
                post_excerpt, post_status, comment_status, post_name,
                post_modified, post_modified_gmt, post_type,
                to_ping, pinged, post_content_filtered,
                comment_count, post_parent, menu_order, post_mime_type
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'revision', '', '', '', ?, ?, ?, '')
            "#,
            posts = self.posts,
        )))
        .bind(existing.author_id)
        .bind(&existing.date)
        .bind(&existing.date)
        .bind(&existing.content)
        .bind(&existing.title)
        .bind(&existing.excerpt)
        .bind(&existing.status)
        .bind(&existing.comment_status)
        .bind(&existing.slug)
        .bind(&existing.modified)
        .bind(&existing.modified)
        .bind(existing.comment_count)
        .bind(post_id)
        .bind(existing.menu_order)
        .execute(&mut *tx)
        .await?;

        // 全量复制快照内容回主文章；类型/父级/评论计数/术语关联/特色封面保持当前版本。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_content = ?, post_excerpt = ?, post_name = ?,
                post_status = ?, comment_status = ?, post_author = ?, menu_order = ?,
                post_modified = ?, post_modified_gmt = ?
            WHERE ID = ?
            "#,
            posts = self.posts,
        )))
        .bind(&revision.title)
        .bind(&revision.content)
        .bind(&revision.excerpt)
        .bind(&revision.slug)
        .bind(&revision.status)
        .bind(&revision.comment_status)
        .bind(revision.author_id)
        .bind(revision.menu_order)
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn trash_post(&self, post_id: i64) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let now = chrono_now_string();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'trash', post_modified = ?, post_modified_gmt = ? WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn restore_post(&self, post_id: i64) -> RepoResult<()> {
        let Some(row) = self.get_post_by_id(post_id).await? else {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        };
        if row.status != "trash" {
            return Err(RepoError::InvalidInput(
                "仅回收站中的文章可恢复".to_string(),
            ));
        }
        let now = chrono_now_string();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'publish', post_modified = ?, post_modified_gmt = ? WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(post_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn publish_due_future_posts(&self, now: &str) -> RepoResult<u64> {
        // post_date 为 TEXT，YYYY-MM-DD HH:MM:SS 字典序即时间序，可直接比较。
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_status = 'publish' WHERE post_type = 'post' AND post_status = 'future' AND post_date <= ?",
            posts = self.posts,
        )))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
    async fn sticky_post_ids(&self) -> RepoResult<Vec<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT option_value FROM {options} WHERE option_name = 'sticky_posts'",
            options = self.options,
        )))
        .fetch_optional(&self.pool)
        .await?;
        let raw: Option<String> = match row {
            Some(r) => Some(r.try_get("option_value")?),
            None => None,
        };
        Ok(raw.as_deref().map(parse_id_list).unwrap_or_default())
    }

    async fn set_sticky(&self, post_id: i64, sticky: bool) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let mut ids = self.sticky_post_ids().await?;
        if sticky {
            if !ids.contains(&post_id) {
                ids.push(post_id);
            }
        } else {
            ids.retain(|&id| id != post_id);
        }
        let value = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {options} (option_name, option_value, autoload) VALUES ('sticky_posts', ?, 'yes')
             ON CONFLICT(option_name) DO UPDATE SET option_value = excluded.option_value",
            options = self.options,
        )))
        .bind(&value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_post_permanently(&self, post_id: i64) -> RepoResult<()> {
        if self.get_post_by_id(post_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到文章".to_string()));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id = ?",
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ?",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        // 级联清理该主文章的修订快照及其关系 / 元数据。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id IN (SELECT ID FROM {posts} WHERE post_type = 'revision' AND post_parent = ?)",
            term_relationships = self.term_relationships,
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id IN (SELECT ID FROM {posts} WHERE post_type = 'revision' AND post_parent = ?)",
            postmeta = self.postmeta,
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE post_type = 'revision' AND post_parent = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE ID = ?",
            posts = self.posts,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn slug_exists(&self, post_type: &str, slug: &str, exclude_id: i64) -> RepoResult<bool> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) AS n FROM {posts} WHERE post_type = ? AND post_name = ? AND ID <> ?",
            posts = self.posts,
        )))
        .bind(post_type)
        .bind(slug)
        .bind(exclude_id)
        .fetch_one(&self.pool)
        .await?;
        let n: i64 = row.try_get("n")?;
        Ok(n > 0)
    }

    async fn set_thumbnail(&self, post_id: i64, thumbnail_id: Option<i64>) -> RepoResult<()> {
        match thumbnail_id {
            None => Ok(()),
            Some(id) if id <= 0 => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id'",
                    postmeta = self.postmeta,
                )))
                .bind(post_id)
                .execute(&self.pool)
                .await?;
                Ok(())
            }
            Some(id) => {
                if self.attachment_by_id(id).await?.is_none() {
                    return Err(RepoError::InvalidInput("封面附件不存在".to_string()));
                }
                let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id' LIMIT 1",
                    postmeta = self.postmeta,
                )))
                .bind(post_id)
                .fetch_optional(&self.pool)
                .await?;
                match existing {
                    Some(_) => {
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_thumbnail_id'",
                            postmeta = self.postmeta,
                        )))
                        .bind(id.to_string())
                        .bind(post_id)
                        .execute(&self.pool)
                        .await?;
                    }
                    None => {
                        sqlx::query(sqlx::AssertSqlSafe(format!(
                            "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_thumbnail_id', ?)",
                            postmeta = self.postmeta,
                        )))
                        .bind(post_id)
                        .bind(id.to_string())
                        .execute(&self.pool)
                        .await?;
                    }
                }
                Ok(())
            }
        }
    }

    async fn post_distribution(&self) -> RepoResult<Vec<(String, i64)>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT post_type || ':' || post_status AS bucket, COUNT(*) AS total
            FROM {posts}
            GROUP BY post_type, post_status
            ORDER BY post_type, post_status
            "#,
            posts = self.posts,
        )))
        .fetch_all(&self.pool)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let bucket: String = row.try_get("bucket")?;
            let total: i64 = row.try_get("total")?;
            result.push((bucket, total));
        }
        Ok(result)
    }

    async fn list_admin_terms(&self, taxonomy: Option<&str>) -> RepoResult<Vec<TermSummary>> {
        let terms = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT t.term_id AS id, t.name, t.slug, tt.taxonomy, tt.description, tt.parent AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE (? IS NULL OR tt.taxonomy = ?)
            ORDER BY tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(taxonomy)
        .bind(taxonomy)
        .fetch_all(&self.pool)
        .await?;
        Ok(terms)
    }

    async fn get_term_by_id(&self, term_id: i64) -> RepoResult<Option<TermSummary>> {
        let term = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT t.term_id AS id, t.name, t.slug, tt.taxonomy, tt.description, tt.parent AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE t.term_id = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(term)
    }

    async fn upsert_term(&self, request: &TermWriteRequest) -> RepoResult<i64> {
        let taxonomy = normalize_taxonomy(&request.taxonomy);
        let slug = if request.slug.trim().is_empty() {
            slugify(&request.name)
        } else {
            slugify(&request.slug)
        };
        let parent = request.parent_id.max(0);

        // 对齐 WP：同 taxonomy 下 slug 或 name 已存在时复用已有术语，不重复建。
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT t.term_id AS id FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = ? AND (t.slug = ? OR t.name = ?)
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&taxonomy)
        .bind(&slug)
        .bind(&request.name)
        .fetch_optional(&self.pool)
        .await?
        {
            let existing: i64 = row.try_get("id")?;
            return Ok(existing);
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {terms} (term_id, name, slug, term_group) VALUES (NULL, ?, ?, 0)",
            terms = self.terms,
        )))
        .bind(&request.name)
        .bind(&slug)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT last_insert_rowid() AS id")
            .fetch_one(&mut *tx)
            .await?;
        let term_id: i64 = id_row.try_get("id")?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {term_taxonomy} (term_taxonomy_id, term_id, taxonomy, description, parent, count) VALUES (?, ?, ?, ?, ?, 0)",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .bind(term_id)
        .bind(&taxonomy)
        .bind(&request.description)
        .bind(parent)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(term_id)
    }

    async fn update_term(&self, term_id: i64, request: &TermWriteRequest) -> RepoResult<()> {
        if self.get_term_by_id(term_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到分类或标签".to_string()));
        }
        let taxonomy = normalize_taxonomy(&request.taxonomy);
        let slug = if request.slug.trim().is_empty() {
            slugify(&request.name)
        } else {
            slugify(&request.slug)
        };
        let parent = request.parent_id.max(0);
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {terms} SET name = ?, slug = ? WHERE term_id = ?",
            terms = self.terms,
        )))
        .bind(&request.name)
        .bind(&slug)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {term_taxonomy} SET taxonomy = ?, description = ?, parent = ? WHERE term_id = ?",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&taxonomy)
        .bind(&request.description)
        .bind(parent)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn delete_term(&self, term_id: i64) -> RepoResult<()> {
        let Some(term) = self.get_term_by_id(term_id).await? else {
            return Err(RepoError::NotFound("未找到分类或标签".to_string()));
        };
        let options = self.site_options().await?;
        if term.taxonomy == "category"
            && options.default_category > 0
            && term.id == options.default_category
        {
            return Err(RepoError::InvalidInput(
                "默认分类不可删除，请先在站点设置中更换默认分类".to_string(),
            ));
        }
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE term_taxonomy_id IN (SELECT term_taxonomy_id FROM {term_taxonomy} WHERE term_id = ?)",
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_taxonomy} WHERE term_id = ?",
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {terms} WHERE term_id = ? AND NOT EXISTS (SELECT 1 FROM {term_taxonomy} tt WHERE tt.term_id = ?)",
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(term_id)
        .bind(term_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn list_post_meta(&self, post_id: i64) -> RepoResult<Vec<(String, String)>> {
        let rows = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(format!(
            "SELECT meta_key, meta_value FROM {postmeta} WHERE post_id = ? ORDER BY meta_key, meta_id",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn set_post_meta(&self, post_id: i64, key: &str, value: &str) -> RepoResult<()> {
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = ?",
            postmeta = self.postmeta,
        )))
        .bind(value)
        .bind(post_id)
        .bind(key)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, ?, ?)",
                postmeta = self.postmeta,
            )))
            .bind(post_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn delete_post_meta(&self, post_id: i64, key: &str) -> RepoResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ? AND meta_key = ?",
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn terms_for_post(&self, post_id: i64) -> RepoResult<Vec<TermSummary>> {
        let terms = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id = ?
              AND tt.taxonomy <> 'post_format'
            ORDER BY tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(terms)
    }

    async fn terms_for_posts(
        &self,
        post_ids: &[i64],
    ) -> RepoResult<HashMap<i64, Vec<TermSummary>>> {
        let mut map: HashMap<i64, Vec<TermSummary>> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"
            SELECT CAST(tr.object_id AS SIGNED) AS post_id, CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id IN ({placeholders})
              AND tt.taxonomy <> 'post_format'
            ORDER BY tr.object_id, tt.taxonomy, t.name
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        );
        let mut query = sqlx::query_as::<_, TermForPostRow>(sqlx::AssertSqlSafe(sql));
        for id in post_ids {
            query = query.bind(*id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        for row in rows {
            map.entry(row.post_id).or_default().push(TermSummary {
                id: row.id,
                name: row.name,
                slug: row.slug,
                taxonomy: row.taxonomy,
                description: row.description,
                parent_id: row.parent_id,
                count: row.count,
            });
        }
        Ok(map)
    }

    async fn post_format(&self, post_id: i64) -> RepoResult<Option<String>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT t.slug FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id = ? AND tt.taxonomy = 'post_format'
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let slug: String = row.try_get("slug")?;
        Ok(crate::post_format::slug_from_term(&slug).map(str::to_string))
    }

    async fn post_formats(&self, post_ids: &[i64]) -> RepoResult<HashMap<i64, String>> {
        let mut map: HashMap<i64, String> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(tr.object_id AS SIGNED) AS post_id, t.slug FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            JOIN {term_relationships} tr ON tr.term_taxonomy_id = tt.term_taxonomy_id
            WHERE tr.object_id IN ({placeholders}) AND tt.taxonomy = 'post_format'
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
            term_relationships = self.term_relationships,
        )));
        for id in post_ids {
            query = query.bind(*id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        for row in rows {
            let post_id: i64 = row.try_get("post_id")?;
            let slug: String = row.try_get("slug")?;
            if let Some(format) = crate::post_format::slug_from_term(&slug) {
                map.insert(post_id, format.to_string());
            }
        }
        Ok(map)
    }

    async fn set_post_format(&self, post_id: i64, format: &str) -> RepoResult<()> {
        let normalized = crate::post_format::normalize(format);
        let term_slug = crate::post_format::term_slug(&normalized);
        let mut tx = self.pool.begin().await?;
        // 先清掉该文章既有的格式关系；`standard` 到此为止
        // （对齐 `wp_set_post_terms( $id, '', 'post_format' )` 只删不加）。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            DELETE FROM {term_relationships}
            WHERE object_id = ? AND term_taxonomy_id IN (
                SELECT term_taxonomy_id FROM {term_taxonomy} WHERE taxonomy = 'post_format'
            )
            "#,
            term_relationships = self.term_relationships,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(post_id)
        .execute(&mut *tx)
        .await?;
        if term_slug.is_empty() {
            tx.commit().await?;
            return Ok(());
        }
        // 术语按 slug 复用；不存在时按 slug 建出（名称落中文标签，WP 侧名称由过滤器覆盖）。
        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(tt.term_taxonomy_id AS SIGNED) AS term_taxonomy_id FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = 'post_format' AND t.slug = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(&term_slug)
        .fetch_optional(&mut *tx)
        .await?;
        let term_taxonomy_id: i64 = match existing {
            Some(row) => row.try_get("term_taxonomy_id")?,
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {terms} (name, slug, term_group) VALUES (?, ?, 0)",
                    terms = self.terms,
                )))
                .bind(crate::post_format::label(&normalized))
                .bind(&term_slug)
                .execute(&mut *tx)
                .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"
                    INSERT INTO {term_taxonomy} (term_id, taxonomy, description, parent, count)
                    SELECT term_id, 'post_format', '', 0, 0 FROM {terms}
                    WHERE slug = ? ORDER BY term_id DESC LIMIT 1
                    "#,
                    term_taxonomy = self.term_taxonomy,
                    terms = self.terms,
                )))
                .bind(&term_slug)
                .execute(&mut *tx)
                .await?;
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"
                    SELECT CAST(tt.term_taxonomy_id AS SIGNED) AS term_taxonomy_id FROM {terms} t
                    JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
                    WHERE tt.taxonomy = 'post_format' AND t.slug = ?
                    LIMIT 1
                    "#,
                    terms = self.terms,
                    term_taxonomy = self.term_taxonomy,
                )))
                .bind(&term_slug)
                .fetch_one(&mut *tx)
                .await?;
                row.try_get("term_taxonomy_id")?
            }
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {term_relationships} (object_id, term_taxonomy_id, term_order) VALUES (?, ?, 0)",
            term_relationships = self.term_relationships,
        )))
        .bind(post_id)
        .bind(term_taxonomy_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn term_by_slug(&self, taxonomy: &str, slug: &str) -> RepoResult<Option<TermSummary>> {
        let slug = crate::util::normalize_path_slug(slug);
        let term = sqlx::query_as::<_, TermSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(t.term_id AS SIGNED) AS id, t.name, t.slug, tt.taxonomy, tt.description, CAST(tt.parent AS SIGNED) AS parent_id, tt.count
            FROM {terms} t
            JOIN {term_taxonomy} tt ON t.term_id = tt.term_id
            WHERE tt.taxonomy = ? AND t.slug = ?
            LIMIT 1
            "#,
            terms = self.terms,
            term_taxonomy = self.term_taxonomy,
        )))
        .bind(taxonomy)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(term)
    }

    async fn list_posts_by_term(
        &self,
        term_id: i64,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<PostRow>> {
        let posts = sqlx::query_as::<_, PostRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT p.ID AS id, p.post_author AS author_id, p.post_date AS date, p.post_title AS title,
                   p.post_excerpt AS excerpt, p.post_name AS slug, p.post_status AS status, p.post_type,
                   p.comment_count, p.post_modified AS modified, p.post_content AS content, p.comment_status,
                   p.post_parent AS parent_id, p.menu_order, p.post_mime_type AS mime_type
            FROM {posts} p
            JOIN {term_relationships} tr ON tr.object_id = p.ID
            WHERE tr.term_taxonomy_id = ?
              AND p.post_type = 'post' AND p.post_status = 'publish'
            ORDER BY p.post_date DESC, p.ID DESC
            LIMIT ? OFFSET ?
            "#,
            posts = self.posts,
            term_relationships = self.term_relationships,
        )))
        .bind(term_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(posts)
    }

    async fn count_posts_by_term(&self, term_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts} p
            JOIN {term_relationships} tr ON tr.object_id = p.ID
            WHERE tr.term_taxonomy_id = ?
              AND p.post_type = 'post' AND p.post_status = 'publish'
            "#,
            posts = self.posts,
            term_relationships = self.term_relationships,
        )))
        .bind(term_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn comment_notify_targets(
        &self,
        post_id: i64,
        comment_id: i64,
    ) -> RepoResult<CommentNotifyTargets> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COALESCE(u.user_email, '') AS post_author_email,
                   COALESCE(pc.comment_author_email, '') AS parent_author_email,
                   COALESCE(c.comment_author_email, '') AS commenter_email,
                   CAST(c.comment_parent AS SIGNED) AS comment_parent
            FROM {comments} c
            JOIN {posts} p ON p.ID = c.comment_post_ID
            LEFT JOIN {users} u ON u.ID = p.post_author
            LEFT JOIN {comments} pc ON pc.comment_ID = c.comment_parent
            WHERE c.comment_ID = ? AND c.comment_post_ID = ?
            LIMIT 1
            "#,
            comments = self.comments,
            posts = self.posts,
            users = self.users,
        )))
        .bind(comment_id)
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(CommentNotifyTargets::default());
        };
        Ok(CommentNotifyTargets {
            post_author_email: row.try_get("post_author_email")?,
            parent_author_email: row.try_get("parent_author_email")?,
            commenter_email: row.try_get("commenter_email")?,
            comment_parent: row.try_get("comment_parent")?,
        })
    }
    async fn attachment_by_id(&self, attachment_id: i64) -> RepoResult<Option<AttachmentSummary>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            WHERE p.ID = ? AND p.post_type = 'attachment'
            LIMIT 1
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(row) => Ok(Some(AttachmentSummary {
                id: row.try_get("id")?,
                title: row.try_get("title")?,
                slug: row.try_get("slug")?,
                mime_type: row.try_get("mime_type")?,
                parent_id: row.try_get("parent_id")?,
                file_path: row.try_get("file_path")?,
                alt: row.try_get("alt")?,
            })),
            None => Ok(None),
        }
    }

    async fn attachment_record_by_id(
        &self,
        attachment_id: i64,
    ) -> RepoResult<Option<AttachmentRecord>> {
        let sql = format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt,
                   CAST(p.post_date AS CHAR) AS date,
                   COALESCE(meta.meta_value, '') AS metadata
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            LEFT JOIN {postmeta} meta ON meta.post_id = p.ID AND meta.meta_key = '_wp_attachment_metadata'
            WHERE p.ID = ? AND p.post_type = 'attachment'
            LIMIT 1
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
        );
        let row = sqlx::query_as::<_, AttachmentRecord>(sqlx::AssertSqlSafe(sql))
            .bind(attachment_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    async fn thumbnail_for_post(&self, post_id: i64) -> RepoResult<Option<AttachmentSummary>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT meta_value FROM {postmeta}
            WHERE post_id = ? AND meta_key = '_thumbnail_id'
            LIMIT 1
            "#,
            postmeta = self.postmeta,
        )))
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let thumbnail_id: i64 = row.try_get::<String, _>("meta_value")?.parse().unwrap_or(0);
        if thumbnail_id <= 0 {
            return Ok(None);
        }
        self.attachment_by_id(thumbnail_id).await
    }

    async fn thumbnails_for_posts(
        &self,
        post_ids: &[i64],
    ) -> RepoResult<HashMap<i64, Option<AttachmentSummary>>> {
        let mut map: HashMap<i64, Option<AttachmentSummary>> = HashMap::new();
        if post_ids.is_empty() {
            return Ok(map);
        }
        let placeholders = post_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let meta_sql = format!(
            r#"
            SELECT CAST(post_id AS SIGNED) AS post_id, meta_value FROM {postmeta}
            WHERE post_id IN ({placeholders}) AND meta_key = '_thumbnail_id'
            "#,
            postmeta = self.postmeta,
        );
        let mut meta_query = sqlx::query(sqlx::AssertSqlSafe(meta_sql));
        for id in post_ids {
            meta_query = meta_query.bind(*id);
        }
        let meta_rows = meta_query.fetch_all(&self.pool).await?;

        let mut thumb_by_post: HashMap<i64, i64> = HashMap::new();
        let mut attach_ids: Vec<i64> = Vec::new();
        for row in meta_rows {
            let post_id: i64 = row.try_get("post_id")?;
            let thumb: i64 = row.try_get::<String, _>("meta_value")?.parse().unwrap_or(0);
            if thumb > 0 {
                thumb_by_post.insert(post_id, thumb);
                if !attach_ids.contains(&thumb) {
                    attach_ids.push(thumb);
                }
            }
        }

        let mut attach_map: HashMap<i64, AttachmentSummary> = HashMap::new();
        if !attach_ids.is_empty() {
            let aplaceholders = attach_ids
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(", ");
            let a_sql = format!(
                r#"
                SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                       p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                       COALESCE(att.meta_value, '') AS file_path, COALESCE(alt.meta_value, '') AS alt
                FROM {posts} p
                LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
                LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
                WHERE p.ID IN ({aplaceholders}) AND p.post_type = 'attachment'
                "#,
                posts = self.posts,
                postmeta = self.postmeta,
            );
            let mut attach_query = sqlx::query(sqlx::AssertSqlSafe(a_sql));
            for id in &attach_ids {
                attach_query = attach_query.bind(*id);
            }
            let rows = attach_query.fetch_all(&self.pool).await?;
            for row in rows {
                let summary = AttachmentSummary {
                    id: row.try_get("id")?,
                    title: row.try_get("title")?,
                    slug: row.try_get("slug")?,
                    mime_type: row.try_get("mime_type")?,
                    parent_id: row.try_get("parent_id")?,
                    file_path: row.try_get("file_path")?,
                    alt: row.try_get("alt")?,
                };
                attach_map.insert(summary.id, summary);
            }
        }

        for post_id in post_ids {
            let thumb = thumb_by_post
                .get(post_id)
                .and_then(|tid| attach_map.get(tid))
                .cloned();
            map.insert(*post_id, thumb);
        }
        Ok(map)
    }

    async fn comments_for_post(
        &self,
        post_id: i64,
        order: &str,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentRow>> {
        let order_by = if order.eq_ignore_ascii_case("desc") {
            "ORDER BY comment_date DESC, comment_ID DESC"
        } else {
            "ORDER BY comment_date ASC, comment_ID ASC"
        };
        let comments = sqlx::query_as::<_, CommentRow>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(comment_ID AS SIGNED) AS id, CAST(comment_post_ID AS SIGNED) AS post_id, comment_author AS author,
                   CAST(comment_date AS CHAR) AS date, comment_content AS content, comment_approved AS approved,
                   comment_type, CAST(comment_parent AS SIGNED) AS parent_id, comment_author_email AS email
            FROM {comments}
            WHERE comment_post_ID = ? AND comment_approved = '1' AND comment_type = 'comment'
            {order_by}
            LIMIT ? OFFSET ?
            "#,
            comments = self.comments,
            order_by = order_by,
        )))
        .bind(post_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(comments)
    }

    async fn count_public_comments(&self, post_id: i64) -> RepoResult<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total FROM {comments}
            WHERE comment_post_ID = ? AND comment_approved = '1' AND comment_type = 'comment'
            "#,
            comments = self.comments,
        )))
        .bind(post_id)
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn create_comment(
        &self,
        request: &CommentWriteRequest,
        verdict: CommentVerdict,
    ) -> RepoResult<i64> {
        let now = chrono_now_string();
        let approved_flag = verdict.as_db_str();
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {comments} (
                comment_post_ID, comment_author, comment_author_email, comment_author_url,
                comment_author_IP, comment_agent, comment_date, comment_date_gmt,
                comment_content, comment_approved, comment_type, comment_parent, user_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'comment', ?, ?)
            "#,
            comments = self.comments,
        )))
        .bind(request.post_id)
        .bind(request.author.trim())
        .bind(request.email.as_deref().unwrap_or_default())
        .bind(request.url.as_deref().unwrap_or_default())
        .bind(request.comment_ip.as_deref().unwrap_or_default())
        .bind(request.agent.as_deref().unwrap_or_default())
        .bind(&now)
        .bind(&now)
        .bind(&request.content)
        .bind(approved_flag)
        .bind(request.parent_id)
        .bind(request.user_id)
        .execute(&mut *tx)
        .await?;

        let id = sqlx::query("SELECT last_insert_rowid() AS id")
            .fetch_one(&mut *tx)
            .await?;
        let comment_id: i64 = id.try_get("id")?;

        if verdict.counts_as_approved() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count + 1 WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(request.post_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(comment_id)
    }

    async fn comment_post_id(&self, comment_id: i64) -> RepoResult<Option<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(comment_post_ID AS SIGNED) AS post_id FROM {comments} WHERE comment_ID = ? LIMIT 1",
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.try_get::<i64, _>("post_id")).transpose()?)
    }

    async fn user_id_by_email(&self, email: &str) -> RepoResult<Option<i64>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS id FROM {users} WHERE user_email = ? LIMIT 1",
            users = self.users,
        )))
        .bind(email.trim())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.try_get::<i64, _>("id")).transpose()?)
    }

    async fn has_approved_comment_history(&self, author: &str, email: &str) -> RepoResult<bool> {
        let author = author.trim();
        let email = email.trim();
        if !email.is_empty() {
            if let Some(uid) = self.user_id_by_email(email).await? {
                let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                    r#"SELECT 1 FROM {comments} WHERE user_id = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
                    comments = self.comments,
                )))
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?;
                return Ok(row.is_some());
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"SELECT 1 FROM {comments} WHERE comment_author = ? AND comment_author_email = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
                comments = self.comments,
            )))
            .bind(author)
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(row.is_some());
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT 1 FROM {comments} WHERE comment_author = ? AND comment_approved = '1' AND comment_type = 'comment' LIMIT 1"#,
            comments = self.comments,
        )))
        .bind(author)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    async fn list_admin_comments(
        &self,
        approved: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<CommentSummary>> {
        let approved_clause = comment_approved_clause(approved);
        let rows = sqlx::query_as::<_, CommentSummary>(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(c.comment_ID AS SIGNED) AS id, CAST(c.comment_post_ID AS SIGNED) AS post_id,
                   COALESCE(p.post_title, '') AS post_title, c.comment_author AS author,
                   CAST(c.comment_date AS CHAR) AS date, c.comment_content AS content,
                   c.comment_approved AS approved, c.comment_type AS comment_type
            FROM {comments} c
            LEFT JOIN {posts} p ON p.ID = c.comment_post_ID
            WHERE c.comment_type = 'comment'
            {approved}
            ORDER BY c.comment_date DESC, c.comment_ID DESC
            LIMIT ? OFFSET ?
            "#,
            comments = self.comments,
            posts = self.posts,
            approved = approved_clause,
        )))
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn count_admin_comments(&self, approved: Option<&str>) -> RepoResult<i64> {
        let approved_clause = comment_approved_clause(approved);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {comments} c
            WHERE c.comment_type = 'comment'
            {approved}
            "#,
            comments = self.comments,
            approved = approved_clause,
        )))
        .fetch_one(&self.pool)
        .await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn set_comment_status(&self, comment_id: i64, verdict: CommentVerdict) -> RepoResult<()> {
        let target = verdict.as_db_str();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT CAST(c.comment_post_ID AS SIGNED) AS post_id, c.comment_approved AS approved,
                   c.comment_type AS comment_type
            FROM {comments} c
            WHERE c.comment_ID = ?
            "#,
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let post_id: i64 = row.try_get("post_id")?;
        let current: String = row.try_get("approved")?;
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论审核".to_string()));
        }
        if current == target {
            return Ok(());
        }
        // 计数只跟「是否已批准」相关：spam / trash / 待审 之间互转不动 comment_count。
        let delta: i64 = match (current == "1", verdict.counts_as_approved()) {
            (false, true) => 1,
            (true, false) => -1,
            _ => 0,
        };

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {comments} SET comment_approved = ? WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(target)
        .bind(comment_id)
        .execute(&mut *tx)
        .await?;

        if delta != 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count + ? WHERE ID = ?",
                posts = self.posts
            )))
            .bind(delta)
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn update_comment(&self, comment_id: i64, author: &str, content: &str) -> RepoResult<()> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT comment_type AS comment_type FROM {comments} WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论编辑".to_string()));
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {comments} SET comment_author = ?, comment_content = ? WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(author.trim())
        .bind(content)
        .bind(comment_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_comment(&self, comment_id: i64) -> RepoResult<()> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT CAST(c.comment_post_ID AS SIGNED) AS post_id, c.comment_approved AS approved,
                      c.comment_type AS comment_type
               FROM {comments} c WHERE c.comment_ID = ?"#,
            comments = self.comments,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => return Err(RepoError::NotFound("未找到评论".to_string())),
        };
        let post_id: i64 = row.try_get("post_id")?;
        let approved: String = row.try_get("approved")?;
        let comment_type: String = row.try_get("comment_type")?;
        if comment_type != "comment" {
            return Err(RepoError::InvalidInput("仅支持普通评论删除".to_string()));
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_ID = ?",
            comments = self.comments,
        )))
        .bind(comment_id)
        .execute(&mut *tx)
        .await?;

        if approved == "1" {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {posts} SET comment_count = comment_count - 1 WHERE ID = ?",
                posts = self.posts,
            )))
            .bind(post_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn comment_admin_by_id(&self, comment_id: i64) -> RepoResult<Option<CommentSummary>> {
        let row = sqlx::query_as::<_, CommentSummary>(sqlx::AssertSqlSafe(format!(
            r#"SELECT CAST(c.comment_ID AS SIGNED) AS id, CAST(c.comment_post_ID AS SIGNED) AS post_id,
                      COALESCE(p.post_title, '') AS post_title, c.comment_author AS author,
                      CAST(c.comment_date AS CHAR) AS date, c.comment_content AS content,
                      c.comment_approved AS approved, c.comment_type AS comment_type
               FROM {comments} c
               LEFT JOIN {posts} p ON p.ID = c.comment_post_ID
               WHERE c.comment_ID = ? AND c.comment_type = 'comment'"#,
            comments = self.comments,
            posts = self.posts,
        )))
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_attachments(
        &self,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> RepoResult<Vec<AttachmentRecord>> {
        let like = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", escape_like(q)));
        let where_clause = if like.is_some() {
            "WHERE p.post_type = 'attachment' AND (p.post_title LIKE ? ESCAPE '!' OR p.post_name LIKE ? ESCAPE '!' OR COALESCE(att.meta_value, '') LIKE ? ESCAPE '!')"
        } else {
            "WHERE p.post_type = 'attachment'"
        };
        let sql = format!(
            r#"
            SELECT CAST(p.ID AS SIGNED) AS id, p.post_title AS title, p.post_name AS slug,
                   p.post_mime_type AS mime_type, CAST(p.post_parent AS SIGNED) AS parent_id,
                   COALESCE(att.meta_value, '') AS file_path,
                   COALESCE(alt.meta_value, '') AS alt,
                   CAST(p.post_date AS CHAR) AS date,
                   COALESCE(meta.meta_value, '') AS metadata
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            LEFT JOIN {postmeta} alt ON alt.post_id = p.ID AND alt.meta_key = '_wp_attachment_image_alt'
            LEFT JOIN {postmeta} meta ON meta.post_id = p.ID AND meta.meta_key = '_wp_attachment_metadata'
            {where_clause}
            ORDER BY p.post_date DESC, p.ID DESC
            LIMIT ? OFFSET ?
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
            where_clause = where_clause,
        );
        let mut sql_query = sqlx::query_as::<_, AttachmentRecord>(sqlx::AssertSqlSafe(sql));
        if let Some(like) = &like {
            sql_query = sql_query.bind(like).bind(like).bind(like);
        }
        sql_query = sql_query.bind(limit).bind(offset);
        let rows = sql_query.fetch_all(&self.pool).await?;
        Ok(rows)
    }

    async fn count_attachments(&self, query: Option<&str>) -> RepoResult<i64> {
        let like = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", escape_like(q)));
        let where_clause = if like.is_some() {
            "WHERE p.post_type = 'attachment' AND (p.post_title LIKE ? ESCAPE '!' OR p.post_name LIKE ? ESCAPE '!' OR COALESCE(att.meta_value, '') LIKE ? ESCAPE '!')"
        } else {
            "WHERE p.post_type = 'attachment'"
        };
        let sql = format!(
            r#"
            SELECT COUNT(*) AS total
            FROM {posts} p
            LEFT JOIN {postmeta} att ON att.post_id = p.ID AND att.meta_key = '_wp_attached_file'
            {where_clause}
            "#,
            posts = self.posts,
            postmeta = self.postmeta,
            where_clause = where_clause,
        );
        let mut sql_query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(like) = &like {
            sql_query = sql_query.bind(like).bind(like).bind(like);
        }
        let row = sql_query.fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        Ok(total)
    }

    async fn delete_attachment(&self, attachment_id: i64) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {term_relationships} WHERE object_id = ?",
            term_relationships = self.term_relationships,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_post_ID = ?",
            comments = self.comments,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        // 对齐 WP `wp_delete_attachment()`：清掉别处指向该附件的 `_thumbnail_id`，
        // 否则文章封面会留下悬空引用，渲染时静默丢图。
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE meta_key = '_thumbnail_id' AND meta_value = ?",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {postmeta} WHERE post_id = ?",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {posts} WHERE ID = ? AND post_type = 'attachment'",
            posts = self.posts,
        )))
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.recompute_term_counts().await?;
        Ok(())
    }

    async fn create_attachment(&self, request: &AttachmentWriteRequest) -> RepoResult<i64> {
        if request.parent_id > 0 && self.get_post_by_id(request.parent_id).await?.is_none() {
            return Err(RepoError::InvalidInput("附件归属文章不存在".to_string()));
        }
        let now = chrono_now_string();
        let guid = format!("/wp-content/uploads/{}", request.file_path);
        let mut tx = self.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO {posts} (
                post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt,
                post_status, comment_status, ping_status, post_password, post_name, to_ping, pinged,
                post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order,
                post_type, post_mime_type, comment_count
            ) VALUES (?, ?, ?, '', ?, '', 'inherit', 'closed', 'closed', '', ?, '', '', ?, ?, '', ?, ?, 0, 'attachment', ?, 0)
            "#,
            posts = self.posts,
        )))
        .bind(request.author_id)
        .bind(&now)
        .bind(&now)
        .bind(&request.title)
        .bind(&request.slug)
        .bind(&now)
        .bind(&now)
        .bind(request.parent_id)
        .bind(&guid)
        .bind(&request.mime_type)
        .execute(&mut *tx)
        .await?;

        let id_row = sqlx::query("SELECT last_insert_rowid() AS id")
            .fetch_one(&mut *tx)
            .await?;
        let attachment_id: i64 = id_row.try_get("id")?;
        let metas = [
            ("_wp_attached_file", request.file_path.as_str()),
            ("_wp_attachment_image_alt", request.alt.as_str()),
            ("_wp_attachment_metadata", request.metadata_json.as_str()),
        ];
        for (key, value) in metas {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, ?, ?)",
                postmeta = self.postmeta,
            )))
            .bind(attachment_id)
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(attachment_id)
    }

    async fn update_attachment(
        &self,
        attachment_id: i64,
        request: &AttachmentUpdateRequest,
    ) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        if request.parent_id > 0 && self.get_post_by_id(request.parent_id).await?.is_none() {
            return Err(RepoError::InvalidInput("附件归属文章不存在".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_title = ?, post_parent = ?, post_modified = ?, post_modified_gmt = ?
            WHERE ID = ? AND post_type = 'attachment'
            "#,
            posts = self.posts,
        )))
        .bind(&request.title)
        .bind(request.parent_id)
        .bind(&now)
        .bind(&now)
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;

        let existing_alt = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_wp_attachment_image_alt' LIMIT 1",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&mut *tx)
        .await?;
        match existing_alt {
            Some(_) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_wp_attachment_image_alt'",
                    postmeta = self.postmeta,
                )))
                .bind(&request.alt)
                .bind(attachment_id)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_wp_attachment_image_alt', ?)",
                    postmeta = self.postmeta,
                )))
                .bind(attachment_id)
                .bind(&request.alt)
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        Ok(())
    }

    /// 回写 `_wp_attachment_metadata`（G-18 图片旋转后宽高、文件大小与派生档会变化）。
    /// 只动元数据与该附件的修改时间，不改标题、归属与 slug。
    async fn update_attachment_metadata(
        &self,
        attachment_id: i64,
        metadata_json: &str,
    ) -> RepoResult<()> {
        if self.attachment_by_id(attachment_id).await?.is_none() {
            return Err(RepoError::NotFound("未找到附件".to_string()));
        }
        let now = chrono_now_string();
        let mut tx = self.pool.begin().await?;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE {posts}
            SET post_modified = ?, post_modified_gmt = ?
            WHERE ID = ? AND post_type = 'attachment'
            "#,
            posts = self.posts,
        )))
        .bind(&now)
        .bind(&now)
        .bind(attachment_id)
        .execute(&mut *tx)
        .await?;

        let existing = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT meta_id FROM {postmeta} WHERE post_id = ? AND meta_key = '_wp_attachment_metadata' LIMIT 1",
            postmeta = self.postmeta,
        )))
        .bind(attachment_id)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(_) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {postmeta} SET meta_value = ? WHERE post_id = ? AND meta_key = '_wp_attachment_metadata'",
                    postmeta = self.postmeta,
                )))
                .bind(metadata_json)
                .bind(attachment_id)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {postmeta} (post_id, meta_key, meta_value) VALUES (?, '_wp_attachment_metadata', ?)",
                    postmeta = self.postmeta,
                )))
                .bind(attachment_id)
                .bind(metadata_json)
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        Ok(())
    }

    async fn list_expired_trash_ids(&self, days: i64) -> RepoResult<Vec<i64>> {
        let cutoff = utc_datetime_days_ago(days);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT CAST(ID AS SIGNED) AS ID FROM {posts} WHERE post_status = 'trash' AND post_modified_gmt < ? \
             AND post_modified_gmt > '1971-01-01 00:00:00' ORDER BY ID",
            posts = self.posts,
        )))
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("ID")?;
            ids.push(id);
        }
        Ok(ids)
    }

    async fn delete_expired_junk_comments(&self, days: i64) -> RepoResult<i64> {
        let cutoff = utc_datetime_days_ago(days);
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {comments} WHERE comment_approved IN ('spam', 'trash') AND comment_date_gmt < ? \
             AND comment_date_gmt > '1971-01-01 00:00:00'",
            comments = self.comments,
        )))
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }
}
