use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 内置默认允许上传的扩展名全集（小写，逗号分隔）：图片 + 受控文档。
pub const DEFAULT_ALLOWED_UPLOAD_MIMES: &str =
    "png,jpg,jpeg,gif,webp,pdf,txt,csv,doc,docx,xls,xlsx,ppt,pptx,zip";

#[derive(Clone, Debug, Default, Serialize)]
pub struct SiteOptions {
    pub title: String,
    pub tagline: String,
    pub home: String,
    pub site_url: String,
    pub posts_per_page: i64,
    pub permalink_structure: String,
    pub category_base: String,
    pub tag_base: String,
    pub timezone_string: String,
    pub gmt_offset: f64,
    pub date_format: String,
    pub time_format: String,
    pub comments_per_page: i64,
    pub comment_order: String,
    pub thread_comments: bool,
    pub thread_comments_depth: i64,
    pub show_on_front: String,
    pub page_on_front: i64,
    pub page_for_posts: i64,
    /// 允许上传的扩展名清单（小写，逗号分隔）；空值回退内置默认全集。
    pub allowed_upload_mimes: String,
    /// 评论审核：开启后新评论一律先入待审（对齐 WP `comment_moderation`）。
    pub comment_moderation: bool,
    /// 曾批准作者豁免开关：开启且该作者此前有已批准评论时，新评论直接通过（对齐 WP
    /// `comment_previously_approved`，缺省视为开启）。
    pub comment_previously_approved: bool,
    /// 审核黑名单关键词（换行 / 空白分隔）；命中任一即入待审（对齐 WP `moderation_keys`）。
    pub moderation_keys: String,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Author {
    pub id: i64,
    pub display_name: String,
}

/// 作者显示名回退链（读取侧等价 WP `the_author()` 口径）：
/// `display_name` → `nickname` → 名 + 姓 → `user_login`；各段为空时顺延下一段。
///
/// 出参均已 trim；名 / 姓拼接时空段自然省略，全空时回退登录名。
pub fn resolve_author_display(
    display_name: &str,
    nickname: &str,
    first_name: &str,
    last_name: &str,
    login: &str,
) -> String {
    let display = display_name.trim();
    if !display.is_empty() {
        return display.to_string();
    }
    let nickname = nickname.trim();
    if !nickname.is_empty() {
        return nickname.to_string();
    }
    let full = format!("{} {}", first_name.trim(), last_name.trim())
        .trim()
        .to_string();
    if !full.is_empty() {
        return full;
    }
    login.trim().to_string()
}

/// 后台能力（最小集合）。一期仅落地后台访问基础能力；后续按 WP 角色/能力表从
/// `wp_usermeta` 解析角色后，在此扩展文章/媒体/术语/设置等细分能力。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    /// 访问后台页面与 API 的基础能力。
    AccessAdmin,
}

/// WP 单站点管理员角色名（存于 `wp_usermeta` 的 `wp_capabilities` 元键）。
const ROLE_ADMINISTRATOR: &str = "administrator";

/// 会话用户持有的能力集合（位标记）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    bits: u8,
}

impl Capabilities {
    /// 当前一期登录用户等价管理员，持有后台全部基础能力。
    pub fn administrator() -> Self {
        Self { bits: 0b1111_1111 }
    }

    /// 空能力集（用于后续无权限/订阅者等场景）。
    pub fn empty() -> Self {
        Self { bits: 0 }
    }

    /// 按 WP 角色名集合映射能力集：仅命中管理员角色时挂后台基础能力，其余角色为空集。
    pub fn from_role_names(roles: &[String]) -> Self {
        if roles.iter().any(|role| role == ROLE_ADMINISTRATOR) {
            Self::administrator()
        } else {
            Self::empty()
        }
    }

    pub fn has(&self, capability: Capability) -> bool {
        let mask = match capability {
            Capability::AccessAdmin => 1 << 0,
        };
        (self.bits & mask) != 0
    }
}

/// 解析 `wp_usermeta` 中 `wp_capabilities` 的 PHP 序列化数组，提取角色名集合。
///
/// 一期只识别字符串键（`s:<len>:"<role>";`），不做完整 PHP 反序列化；值为布尔项，
/// 角色名均以引号包裹。解析结果去重、保持出现顺序。
pub fn wp_capability_roles(meta_value: &str) -> Vec<String> {
    let mut roles = Vec::new();
    let mut rest = meta_value;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let role = after[..end].trim().to_string();
        if !role.is_empty() && !roles.iter().any(|r| r == &role) {
            roles.push(role);
        }
        rest = &after[end + 1..];
    }
    roles
}

/// 后台登录账号的最小只读视图；不含邮箱、密码哈希等敏感列。
#[derive(Clone, Debug, Serialize)]
pub struct AdminUser {
    pub id: i64,
    pub user_login: String,
    pub display_name: String,
    pub capabilities: Capabilities,
}

/// 登录校验专用的凭据视图；`user_pass` 不参与序列化，验证后立即丢弃。
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AdminCredential {
    pub id: i64,
    pub user_login: String,
    pub display_name: String,
    pub user_pass: String,
}

impl AdminCredential {
    /// 转换为会话用户；沿用现状口径挂管理员能力集（兼容缺角色元数据的回退场景）。
    pub fn into_user(self) -> AdminUser {
        self.into_user_with_capabilities(Capabilities::administrator())
    }

    /// 按已解析的能力集转换为会话用户。
    pub fn into_user_with_capabilities(self, capabilities: Capabilities) -> AdminUser {
        AdminUser {
            id: self.id,
            user_login: self.user_login,
            display_name: self.display_name,
            capabilities,
        }
    }
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct TermSummary {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub taxonomy: String,
    pub description: String,
    pub parent_id: i64,
    pub count: i64,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct AttachmentSummary {
    pub id: i64,
    pub title: String,
    pub slug: String,
    pub mime_type: String,
    pub parent_id: i64,
    pub file_path: String,
    pub alt: String,
}

/// 后台媒体库使用的附件记录，含 `_wp_attachment_metadata` 原始 JSON。
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct AttachmentRecord {
    pub id: i64,
    pub title: String,
    pub slug: String,
    pub mime_type: String,
    pub parent_id: i64,
    pub file_path: String,
    pub alt: String,
    pub date: String,
    pub metadata: String,
}

/// 新增附件记录时写入 `wp_posts` 与 `wp_postmeta` 的数据。
#[derive(Clone, Debug)]
pub struct AttachmentWriteRequest {
    pub author_id: i64,
    pub title: String,
    pub slug: String,
    pub mime_type: String,
    pub parent_id: i64,
    pub file_path: String,
    pub alt: String,
    pub metadata_json: String,
}

/// 附件编辑回写：标题、替代文本与归属文章；不改文件、尺寸与 slug。
#[derive(Clone, Debug, serde::Deserialize)]
pub struct AttachmentUpdateRequest {
    pub title: String,
    pub alt: String,
    pub parent_id: i64,
}

/// WordPress `_wp_attachment_metadata` 中与图片相关的字段。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AttachmentMetadata {
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub filesize: u64,
    #[serde(default)]
    pub sizes: std::collections::BTreeMap<String, AttachmentImageSize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentImageSize {
    pub file: String,
    pub width: u32,
    pub height: u32,
    #[serde(rename = "mime-type")]
    pub mime_type: String,
}

/// 后台媒体库与 `/admin/api/media` 返回的附件视图。
#[derive(Clone, Debug, Serialize)]
pub struct MediaItem {
    pub id: i64,
    pub title: String,
    pub slug: String,
    pub mime_type: String,
    pub parent_id: i64,
    pub file_path: String,
    pub url: String,
    pub alt: String,
    pub date: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub filesize: Option<u64>,
    pub thumbnail_file: Option<String>,
    pub thumbnail_url: Option<String>,
    pub thumbnail_width: Option<u32>,
    pub thumbnail_height: Option<u32>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct CommentRow {
    pub id: i64,
    pub post_id: i64,
    pub author: String,
    pub date: String,
    pub content: String,
    pub approved: String,
    pub comment_type: String,
    pub parent_id: i64,
}

/// 嵌套评论树节点；仅领域/视图层使用，不承接 DB 行映射。
#[derive(Clone, Debug, Serialize)]
pub struct CommentNode {
    #[serde(flatten)]
    pub comment: CommentRow,
    pub children: Vec<CommentNode>,
}

/// 把扁平评论行按 `comment_parent` 组装为嵌套树；父评论缺失或 `parent_id=0` 时作为根节点。
/// 子节点顺序沿用入参顺序（查询已按日期/ID 排序）。
pub fn build_comment_tree(rows: Vec<CommentRow>) -> Vec<CommentNode> {
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut nodes: HashMap<i64, CommentNode> = HashMap::new();
    for r in rows {
        nodes.insert(
            r.id,
            CommentNode {
                comment: r,
                children: Vec::new(),
            },
        );
    }
    let mut child_ids: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut root_ids: Vec<i64> = Vec::new();
    for id in &ids {
        let parent = nodes[id].comment.parent_id;
        if parent != 0 && nodes.contains_key(&parent) {
            child_ids.entry(parent).or_default().push(*id);
        } else {
            root_ids.push(*id);
        }
    }

    fn assemble(
        node_id: i64,
        nodes: &HashMap<i64, CommentNode>,
        child_ids: &HashMap<i64, Vec<i64>>,
    ) -> CommentNode {
        let base = &nodes[&node_id];
        let children = child_ids
            .get(&node_id)
            .map(|ids| {
                ids.iter()
                    .map(|child_id| assemble(*child_id, nodes, child_ids))
                    .collect()
            })
            .unwrap_or_default();
        CommentNode {
            comment: base.comment.clone(),
            children,
        }
    }

    root_ids
        .iter()
        .map(|id| assemble(*id, &nodes, &child_ids))
        .collect()
}

/// 后台评论列表摘要：额外带上所属文章标题，供后台列表展示。
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct CommentSummary {
    pub id: i64,
    pub post_id: i64,
    pub post_title: String,
    pub author: String,
    pub date: String,
    pub content: String,
    pub approved: String,
    pub comment_type: String,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct PostRow {
    pub id: i64,
    pub author_id: i64,
    pub date: String,
    pub title: String,
    pub excerpt: String,
    pub slug: String,
    pub status: String,
    pub post_type: String,
    pub comment_count: i64,
    pub modified: String,
    pub content: String,
    pub comment_status: String,
    pub parent_id: i64,
    pub menu_order: i64,
    pub mime_type: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PostListItem {
    pub id: i64,
    pub title: String,
    pub excerpt: String,
    pub author: String,
    pub date: String,
    pub slug: String,
    pub comment_count: i64,
    pub modified: String,
    pub url: String,
    pub terms: Vec<TermSummary>,
    pub thumbnail: Option<AttachmentSummary>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PostWriteRequest {
    pub title: String,
    pub content: String,
    pub excerpt: String,
    pub slug: String,
    pub status: String,
    pub post_type: String,
    #[serde(default)]
    pub author_id: Option<i64>,
    #[serde(default)]
    pub comment_status: String,
    #[serde(default)]
    pub terms: Vec<i64>,
    /// 父级页面 ID（`post_parent`）；`None` / `0` 为顶层。
    #[serde(default)]
    pub parent_id: Option<i64>,
    /// 页面同级排序权重（`menu_order`）；缺省 `0`。
    #[serde(default)]
    pub menu_order: Option<i64>,
    /// 特色封面附件 ID。`None` 表示未提交该字段（更新时保留既有封面）；
    /// `Some(0)` 表示解绑封面；`Some(n>0)` 挂到对应附件（须为 attachment 类型）。
    #[serde(default)]
    pub thumbnail_id: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SettingsWriteRequest {
    pub title: String,
    pub tagline: String,
    pub home: String,
    pub site_url: String,
    pub posts_per_page: i64,
    pub permalink_structure: String,
    pub category_base: String,
    pub tag_base: String,
    pub timezone_string: String,
    pub gmt_offset: f64,
    pub date_format: String,
    pub time_format: String,
    pub comments_per_page: i64,
    pub comment_order: String,
    pub thread_comments: bool,
    pub thread_comments_depth: i64,
    pub show_on_front: String,
    pub page_on_front: i64,
    pub page_for_posts: i64,
    #[serde(default)]
    pub allowed_upload_mimes: String,
    /// 评论审核开关（`comment_moderation`）。
    #[serde(default)]
    pub comment_moderation: bool,
    /// 曾批准作者豁免开关（`comment_previously_approved`，缺省视为开启）。
    #[serde(default = "default_true")]
    pub comment_previously_approved: bool,
    /// 审核黑名单关键词（`moderation_keys`）。
    #[serde(default)]
    pub moderation_keys: String,
}

/// `comment_previously_approved` 缺省回退值：WP 默认开启豁免。
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct TermWriteRequest {
    pub name: String,
    pub slug: String,
    pub taxonomy: String,
    pub description: String,
    #[serde(default)]
    pub parent_id: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct PostDetail {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub excerpt: String,
    pub author: String,
    pub date: String,
    pub modified: String,
    pub slug: String,
    pub comment_status: String,
    pub terms: Vec<TermSummary>,
    pub comments: Vec<CommentRow>,
    pub comment_page: i64,
    pub comment_total_pages: i64,
    pub thumbnail: Option<AttachmentSummary>,
    pub url: String,
}

/// 前台访客评论提交。邮箱、网址、IP、UA 落库但前台 / API 继续去敏，不展示邮箱 / IP。
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct CommentWriteRequest {
    pub post_id: i64,
    pub author: String,
    pub content: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub comment_ip: Option<String>,
    /// 浏览器 User-Agent（`comment_agent`），由服务端从请求头采集。
    #[serde(default)]
    pub agent: Option<String>,
}

/// 后台评论编辑请求：回写作者与内容。
#[derive(Clone, Debug, Deserialize)]
pub struct CommentEditRequest {
    pub author: String,
    pub content: String,
}

/// 评论审核判定纯函数，对齐 WP `check_comment()` / `wp_check_comment_data()` 的最小口径：
/// 1. 全局审核开启 → 待审；
/// 2. 命中黑名单关键词 → 待审；
/// 3. 豁免开启且作者有已批准历史 → 通过；
/// 4. 其余 → 通过。
///
/// 入参均已由调用方从站点选项与历史查询中取得，本函数不含 SQL / HTTP。
pub fn decide_comment_approved(
    moderation: bool,
    previously_approved: bool,
    has_approved_history: bool,
    hits_moderation_key: bool,
) -> bool {
    if moderation {
        return false;
    }
    if hits_moderation_key {
        return false;
    }
    if previously_approved && has_approved_history {
        return true;
    }
    true
}

/// 判断评论作者 / 内容 / 邮箱 / 网址是否命中任一审核黑名单关键词（子串、大小写不敏感）。
pub fn moderation_key_hit(keys: &str, author: &str, content: &str, email: &str, url: &str) -> bool {
    let haystack = [author, content, email, url]
        .join("\n")
        .to_ascii_lowercase();
    keys.split(|c: char| c == '\n' || c == ',' || c.is_whitespace())
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .any(|k| haystack.contains(&k.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_administrator_role_from_serialized_capabilities() {
        let serialized = "a:1:{s:13:\"administrator\";b:1;}";
        assert_eq!(
            wp_capability_roles(serialized),
            vec!["administrator".to_string()]
        );
    }

    #[test]
    fn parses_multiple_roles_and_deduplicates() {
        let serialized = "a:2:{s:6:\"editor\";b:1;s:13:\"administrator\";b:1;s:6:\"editor\";b:1;}";
        let roles = wp_capability_roles(serialized);
        assert_eq!(
            roles,
            vec!["editor".to_string(), "administrator".to_string()]
        );
    }

    #[test]
    fn empty_or_garbled_value_yields_no_roles() {
        assert!(wp_capability_roles("").is_empty());
        assert!(wp_capability_roles("not-a-serialized-array").is_empty());
        assert!(wp_capability_roles("a:0:{}").is_empty());
    }

    #[test]
    fn role_names_map_to_capability_set() {
        let admin = Capabilities::from_role_names(&["administrator".to_string()]);
        assert!(admin.has(Capability::AccessAdmin));

        let editor = Capabilities::from_role_names(&["editor".to_string(), "author".to_string()]);
        assert!(!editor.has(Capability::AccessAdmin));

        let empty = Capabilities::from_role_names(&[]);
        assert!(!empty.has(Capability::AccessAdmin));
    }

    #[test]
    fn comment_approval_moderation_holds_new_comment() {
        assert!(!decide_comment_approved(true, true, true, false));
    }

    #[test]
    fn comment_approval_moderation_key_hit_holds_comment() {
        assert!(!decide_comment_approved(false, true, true, true));
    }

    #[test]
    fn comment_approval_returns_when_previously_approved() {
        assert!(decide_comment_approved(false, true, true, false));
    }

    #[test]
    fn comment_approval_approves_fresh_visitor_without_history() {
        assert!(decide_comment_approved(false, true, false, false));
        assert!(decide_comment_approved(false, false, false, false));
    }

    #[test]
    fn author_display_prefers_display_then_nickname_then_full_name_then_login() {
        // display_name 非空优先。
        assert_eq!(
            resolve_author_display("显示名", "昵称", "名", "姓", "login"),
            "显示名"
        );
        // display_name 为空白 → nickname。
        assert_eq!(
            resolve_author_display(" ", "昵称", "名", "姓", "login"),
            "昵称"
        );
        // display / nickname 为空 → 名 + 姓（空格拼接后 trim）。
        assert_eq!(resolve_author_display("", "", "名", "姓", "login"), "名 姓");
        // 名 / 姓单边为空时自然省略。
        assert_eq!(resolve_author_display("", "", " 名 ", "", "login"), "名");
        assert_eq!(resolve_author_display("", "", "", "姓", "login"), "姓");
        // 全部为空 → 回退登录名并 trim。
        assert_eq!(resolve_author_display("", "", "", "", "  login "), "login");
    }

    #[test]
    fn moderation_key_match_is_case_insensitive_substring() {
        assert!(moderation_key_hit(
            "Spam",
            "Mr Spammer",
            "hello there",
            "",
            ""
        ));
        assert!(!moderation_key_hit("spam", "Alice", "fine comment", "", ""));
        assert!(moderation_key_hit(
            "viagra, casino",
            "Bob",
            "buy viagra now",
            "",
            ""
        ));
    }

    fn row(id: i64, parent_id: i64, author: &str) -> CommentRow {
        CommentRow {
            id,
            post_id: 1,
            author: author.to_string(),
            date: "2026-01-01 10:00:00".to_string(),
            content: format!("c{id}"),
            approved: "1".to_string(),
            comment_type: "comment".to_string(),
            parent_id,
        }
    }

    #[test]
    fn builds_nested_tree_from_parent_children_links() {
        let rows = vec![
            row(1, 0, "甲"),
            row(2, 1, "乙"),
            row(3, 1, "丙"),
            row(4, 2, "丁"),
        ];
        let tree = build_comment_tree(rows);
        assert_eq!(tree.len(), 1);
        let root = &tree[0];
        assert_eq!(root.comment.id, 1);
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[0].comment.id, 2);
        assert_eq!(root.children[1].comment.id, 3);
        assert_eq!(root.children[0].children.len(), 1);
        assert_eq!(root.children[0].children[0].comment.id, 4);
    }

    #[test]
    fn orphan_parent_falls_back_to_root_and_order_preserved() {
        // 父评论缺失（parent_id 指向不存在的评论）时作为根节点，不丢失内容。
        let rows = vec![row(2, 999, "乙"), row(1, 0, "甲"), row(3, 0, "丙")];
        let tree = build_comment_tree(rows);
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[0].comment.id, 2);
        assert_eq!(tree[1].comment.id, 1);
        assert_eq!(tree[2].comment.id, 3);
        assert!(tree[0].children.is_empty());
    }
}
