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
    /// 单条评论允许的外链标签数上限（对齐 WP `comment_max_links`）；0 表示关闭阈值检查。
    pub comment_max_links: i64,
    /// 不允许评论关键词（换行 / 空白分隔）；命中任一即标记为垃圾（对齐 WP `disallowed_keys`）。
    pub disallowed_keys: String,
    /// 新评论发布后通知管理员（对齐 WP `comments_notify`，缺省开启）。
    pub comments_notify: bool,
    /// 评论进入待审时通知管理员（对齐 WP `moderation_notify`，缺省开启）。
    pub moderation_notify: bool,
    /// 是否在前台评论列表展示头像（对齐 WP `show_avatars`，缺省开启）。
    pub show_avatars: bool,
    /// 默认头像样式（对齐 WP `avatar_default`，白名单归一化后透传 Gravatar `d` 参数）。
    pub avatar_default: String,
    /// 站点管理员邮箱（对齐 WP `admin_email`）。
    pub admin_email: String,
    /// 新文章默认分类 ID（对齐 WP `default_category`；缺省 1，即未分类）。
    pub default_category: i64,
    /// 隐私政策页页面 ID（对齐 WP `wp_page_for_privacy_policy`；0 表示未设置）。
    pub page_for_privacy_policy: i64,
    /// 搜索引擎可见性：关闭时告知搜索引擎不收录（对齐 WP `blog_public`，缺省开启）。
    pub blog_public: bool,
    /// 新评论默认状态（对齐 WP `default_comment_status`）：`open` / `closed`。
    pub default_comment_status: String,
    /// 缩略图宽 / 高（像素，对齐 WP `thumbnail_size_w` / `thumbnail_size_h`）。
    pub thumbnail_size_w: i64,
    pub thumbnail_size_h: i64,
    /// 中等尺寸宽 / 高（像素，对齐 WP `medium_size_w` / `medium_size_h`，缺省 300）。
    pub medium_size_w: i64,
    pub medium_size_h: i64,
    /// 大尺寸宽 / 高（像素，对齐 WP `large_size_w` / `large_size_h`，缺省 1024）。
    pub large_size_w: i64,
    pub large_size_h: i64,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Author {
    pub id: i64,
    pub display_name: String,
    /// `wp_users.user_nicename`，固定链接 `%author%` 段取此值（对齐 WP `get_author_posts_url()`）。
    pub nicename: String,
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

/// 后台能力（最小分组集合，对齐 WP 默认角色的能力边界，不照搬全量 capability 表）。
/// 能力分组按我们现有后台路由划分：文章 / 术语 / 评论 / 媒体 / 设置 / 用户。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    /// 访问后台页面与 API 的基础能力（进入后台）。
    AccessAdmin,
    /// 文章后台：列表 / 新建 / 编辑 / 回收站 / 永久删除。
    ManagePosts,
    /// 分类 / 标签后台：列表 / 新建 / 编辑 / 删除。
    ManageTerms,
    /// 评论后台：列表 / 批准 / 驳回 / 编辑 / 永久删除。
    ManageComments,
    /// 媒体后台：列表 / 上传 / 编辑 / 删除。
    ManageMedia,
    /// 站点设置读取 / 回写。
    ManageSettings,
    /// 用户后台：列表 / 新增 / 编辑。
    ManageUsers,
    /// 读取他人私密文章：对齐 WP `read_private_posts`，只授给编辑及以上。
    ReadPrivatePosts,
}

impl Capability {
    const fn mask(self) -> u16 {
        match self {
            Capability::AccessAdmin => 1 << 0,
            Capability::ManagePosts => 1 << 1,
            Capability::ManageTerms => 1 << 2,
            Capability::ManageComments => 1 << 3,
            Capability::ManageMedia => 1 << 4,
            Capability::ManageSettings => 1 << 5,
            Capability::ManageUsers => 1 << 6,
            Capability::ReadPrivatePosts => 1 << 7,
        }
    }
}

/// WP 单站点角色名（存于 `wp_usermeta` 的 `wp_capabilities` 元键）。
const ROLE_ADMINISTRATOR: &str = "administrator";
const ROLE_EDITOR: &str = "editor";
const ROLE_AUTHOR: &str = "author";
const ROLE_CONTRIBUTOR: &str = "contributor";
const ROLE_SUBSCRIBER: &str = "subscriber";

/// 会话用户持有的能力集合（位标记）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    bits: u16,
}

impl Capabilities {
    /// 管理员持有全部分组能力。
    pub fn administrator() -> Self {
        Self { bits: u16::MAX }
    }

    /// 空能力集（无后台权限 / 订阅者等场景）。
    pub fn empty() -> Self {
        Self { bits: 0 }
    }

    fn administrator_bits() -> u16 {
        Self::administrator().bits
    }

    /// 编辑者：后台访问 + 文章 + 术语 + 评论 + 媒体；不含设置与用户管理。
    const EDITOR_BITS: u16 = Capability::AccessAdmin.mask()
        | Capability::ManagePosts.mask()
        | Capability::ManageTerms.mask()
        | Capability::ManageComments.mask()
        | Capability::ManageMedia.mask()
        | Capability::ReadPrivatePosts.mask();

    /// 作者：后台访问 + 文章 + 媒体。
    const AUTHOR_BITS: u16 = Capability::AccessAdmin.mask()
        | Capability::ManagePosts.mask()
        | Capability::ManageMedia.mask();

    /// 投稿者：后台访问 + 文章（草稿 / 投稿），不开放媒体上传。
    const CONTRIBUTOR_BITS: u16 = Capability::AccessAdmin.mask() | Capability::ManagePosts.mask();

    /// 按 WP 角色名集合映射能力集：多角色能力取并集；未知角色 / 订阅者不授予能力。
    pub fn from_role_names(roles: &[String]) -> Self {
        let mut bits = 0u16;
        for role in roles {
            let group = match role.as_str() {
                ROLE_ADMINISTRATOR => Self::administrator_bits(),
                ROLE_EDITOR => Self::EDITOR_BITS,
                ROLE_AUTHOR => Self::AUTHOR_BITS,
                ROLE_CONTRIBUTOR => Self::CONTRIBUTOR_BITS,
                ROLE_SUBSCRIBER => 0,
                _ => 0,
            };
            bits |= group;
        }
        Self { bits }
    }

    pub fn has(&self, capability: Capability) -> bool {
        (self.bits & capability.mask()) != 0
    }
}

/// 将角色名集合序列化为 WP `wp_capabilities` 元键值（PHP 序列化数组），供用户新建 / 编辑落库。
/// 与 `wp_capability_roles` 互为往返；去重、保持出现顺序。
pub fn serialize_capabilities(roles: &[String]) -> String {
    let mut dedup: Vec<&str> = Vec::new();
    for role in roles {
        if !dedup.contains(&role.as_str()) {
            dedup.push(role.as_str());
        }
    }
    let mut body = String::new();
    for role in &dedup {
        body.push_str(&format!("s:{}:\"{}\";b:1;", role.len(), role));
    }
    format!("a:{}:{{{}}}", dedup.len(), body)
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

/// 后台用户列表只读视图；不含密码哈希等敏感列。
#[derive(Clone, Debug, Serialize)]
pub struct AdminUserView {
    pub id: i64,
    pub user_login: String,
    pub user_email: String,
    pub display_name: String,
    pub user_nicename: String,
    pub roles: Vec<String>,
    pub nickname: String,
    pub first_name: String,
    pub last_name: String,
    pub description: String,
}

/// 新建后台用户的写请求；密码以已算好的 WP 哈希传入，不落明文。
#[derive(Clone, Debug)]
pub struct NewAdminUser {
    pub user_login: String,
    pub user_email: String,
    pub display_name: String,
    pub password_hash: String,
    pub roles: Vec<String>,
}

/// 找回密码命中用户的只读视图：按登录名或邮箱查找，不含口令哈希。
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ResetUser {
    pub id: i64,
    pub user_login: String,
    pub user_email: String,
}

/// 有效找回密码令牌解析结果；过期判定由调用方按 Unix 秒时间戳在 Rust 侧完成。
#[derive(Clone, Debug)]
pub struct ResetToken {
    pub token: String,
    pub user_id: i64,
    pub expires_at: i64,
}

/// 更新后台用户；角色与密码为可选项，缺省保持原值。昵称 / 名 / 姓 / 简介按全字段回写。
#[derive(Clone, Debug, Default)]
pub struct AdminUserUpdate {
    pub display_name: String,
    pub user_email: String,
    pub roles: Option<Vec<String>>,
    pub password_hash: Option<String>,
    pub nickname: String,
    pub first_name: String,
    pub last_name: String,
    pub description: String,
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
    /// G-29：原图被 `-scaled` / `-rotated` 替换时，记录上传原件的 basename
    /// （对齐 `wp_create_image_subsizes()` 的 `$image_meta['original_image']`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_image: Option<String>,
    /// G-29：EXIF/IPTC 子元数据；本项目只落 `orientation`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_meta: Option<AttachmentImageMeta>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AttachmentImageMeta {
    /// 转正并另存 `-rotated` 后置 1，表示像素方向已是正立。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<u32>,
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
    /// 评论作者邮箱；仅服务端派生头像 URL 使用，不进入公开 JSON 响应。
    #[serde(skip_serializing)]
    pub email: String,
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

/// 评论通知收件人快照（G-14）：评论通过后通知文章作者与被回复的评论作者。
///
/// `comment_parent` 非 0 表示该评论是回复，用来决定父评论作者的措辞是「回复」而非「新评论」。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommentNotifyTargets {
    pub post_author_email: String,
    pub parent_author_email: String,
    pub commenter_email: String,
    pub comment_parent: i64,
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
    /// 站点本地时间（`YYYY-MM-DD HH:MM:SS`），对齐 WP REST 的 `date`。
    pub date: String,
    /// 库内 UTC 原值，对齐 WP REST 的 `date_gmt`。
    pub date_gmt: String,
    pub slug: String,
    pub comment_count: i64,
    /// 站点本地时间，对齐 WP REST 的 `modified`。
    pub modified: String,
    /// 库内 UTC 原值，对齐 WP REST 的 `modified_gmt`。
    pub modified_gmt: String,
    pub url: String,
    pub terms: Vec<TermSummary>,
    pub thumbnail: Option<AttachmentSummary>,
    /// 文章设了查看口令且访客尚未通过口令校验（G-20）。
    /// 置位时 `excerpt` 已被替换为受保护提示，正文/摘要不外泄。
    #[serde(default)]
    pub password_required: bool,
    /// 文章格式 slug（`post_format` 分类法；无格式为 `"standard"`，对齐 WP REST 的 `format`）。
    #[serde(default)]
    pub format: String,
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
    /// 定时发布时刻，**站点本地时间**字符串（`YYYY-MM-DDTHH:MM` 或 `YYYY-MM-DD HH:MM[:SS]`）。
    /// 仅在 `status = "future"` 时生效：写入前按站点 `gmt_offset` 换算成 UTC 存入
    /// `post_date` / `post_date_gmt`；若换算结果已不晚于当前时刻，状态直接落为 `publish`。
    /// 缺省或空串表示未提交该字段（沿用既有行为）。
    #[serde(default)]
    pub scheduled_at: Option<String>,
    /// 文章查看口令（`wp_posts.post_password`，G-20 / Q23：明文原样存、原样比较，后台可见）。
    /// `None` 表示本次未提交该字段（更新时保留既有口令）；`Some("")` 表示清空口令、文章转公开；
    /// `Some(s)` 表示设为 `s`（超过 255 字符由上层拒绝，对齐 `wp_posts.post_password` 列宽）。
    #[serde(default)]
    pub password: Option<String>,
    /// 文章格式（G-21）：`None` = 未提交该字段（更新时保留既有格式）；
    /// `Some("")` / `Some("standard")` = 标准格式（清除 `post_format` 术语）；
    /// `Some(slug)` = 该格式（未知 slug 按 WP `set_post_format()` 收敛为标准格式）。
    #[serde(default)]
    pub format: Option<String>,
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
    /// 单条评论允许的外链标签数上限（`comment_max_links`）；0 表示关闭。
    #[serde(default)]
    pub comment_max_links: i64,
    /// 不允许评论关键词（`disallowed_keys`）。
    #[serde(default)]
    pub disallowed_keys: String,
    /// 新评论发布后通知管理员（`comments_notify`，缺省开启；库内无记录时读取侧视为开）。
    #[serde(default)]
    pub comments_notify: bool,
    /// 评论进入待审时通知管理员（`moderation_notify`，缺省开启；库内无记录时读取侧视为开）。
    #[serde(default)]
    pub moderation_notify: bool,
    /// 是否在前台评论列表展示头像（`show_avatars`，缺省开启；库内无记录时读取侧视为开）。
    #[serde(default = "default_true")]
    pub show_avatars: bool,
    /// 默认头像样式（`avatar_default`，缺省 `mp`；非法值读取侧归一化为 `mp`）。
    #[serde(default)]
    pub avatar_default: String,
    /// 站点管理员邮箱（`admin_email`）。
    #[serde(default)]
    pub admin_email: String,
    /// 新文章默认分类 ID（`default_category`）。
    #[serde(default)]
    pub default_category: i64,
    /// 隐私政策页页面 ID（`wp_page_for_privacy_policy`）。
    #[serde(default)]
    pub page_for_privacy_policy: i64,
    /// 搜索引擎可见性（`blog_public`，缺省开启）。
    #[serde(default = "default_true")]
    pub blog_public: bool,
    /// 新评论默认状态（`default_comment_status`）：`open` / `closed`。
    #[serde(default)]
    pub default_comment_status: String,
    /// 缩略图宽 / 高（像素）。
    #[serde(default)]
    pub thumbnail_size_w: i64,
    #[serde(default)]
    pub thumbnail_size_h: i64,
    /// 中等尺寸宽 / 高（像素）。
    #[serde(default)]
    pub medium_size_w: i64,
    #[serde(default)]
    pub medium_size_h: i64,
    /// 大尺寸宽 / 高（像素）。
    #[serde(default)]
    pub large_size_w: i64,
    #[serde(default)]
    pub large_size_h: i64,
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
    /// 站点本地时间（`YYYY-MM-DD HH:MM:SS`），对齐 WP REST 的 `date`。
    pub date: String,
    /// 库内 UTC 原值，对齐 WP REST 的 `date_gmt`。
    pub date_gmt: String,
    /// 站点本地时间，对齐 WP REST 的 `modified`。
    pub modified: String,
    /// 库内 UTC 原值，对齐 WP REST 的 `modified_gmt`。
    pub modified_gmt: String,
    pub slug: String,
    pub comment_status: String,
    pub terms: Vec<TermSummary>,
    pub comments: Vec<CommentRow>,
    pub comment_page: i64,
    pub comment_total_pages: i64,
    pub thumbnail: Option<AttachmentSummary>,
    /// 封面图的 `srcset` 候选串（G-18）；无派生档或元数据缺失时为 `None`，前台只输出单张 `src`。
    #[serde(default)]
    pub thumbnail_srcset: Option<String>,
    /// 与 `thumbnail_srcset` 配套的 `sizes` 提示；两者同生同灭。
    #[serde(default)]
    pub thumbnail_sizes: Option<String>,
    pub url: String,
    /// 文章设了口令且当前请求未通过口令校验（G-20）；置位时 `content` / `excerpt` / `comments` 已清空。
    #[serde(default)]
    pub password_required: bool,
    /// 文章格式 slug（G-21；无格式为 `"standard"`，对齐 WP REST 的 `format`）。
    #[serde(default)]
    pub format: String,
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
    /// 关联注册用户 ID；前台访客评论为 0，登录用户评论通路后续接线。
    #[serde(default)]
    pub user_id: i64,
    /// 父评论 ID（`comment_parent`）；0 为顶级评论。提交时校验父评论存在且同属一篇文章。
    #[serde(default)]
    pub parent_id: i64,
}

/// 后台评论编辑请求：回写作者与内容。
#[derive(Clone, Debug, Deserialize)]
pub struct CommentEditRequest {
    pub author: String,
    pub content: String,
}

/// 评论审核落库状态，对齐 WP `comment_approved` 取值。
///
/// `Trash`（`comment_approved='trash'`）不由自动判定产生——WP 里只有后台
/// `wp_trash_comment()` 会写这个值，自动判定链路（`check_comment()`）只会给出
/// 已批准 / 待审 / 垃圾三种结果，故 [`decide_comment_verdict`] 不返回该变体。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentVerdict {
    /// 已批准（`comment_approved='1'`），计入文章评论计数。
    Approved,
    /// 待审（`comment_approved='0'`），不计入计数。
    Pending,
    /// 垃圾（`comment_approved='spam'`），不计入计数。
    Spam,
    /// 垃圾箱（`comment_approved='trash'`），仅由后台手动移入，不计入计数。
    Trash,
}

impl CommentVerdict {
    /// 落库字符串值。
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Approved => "1",
            Self::Pending => "0",
            Self::Spam => "spam",
            Self::Trash => "trash",
        }
    }

    /// 是否计入文章公开评论计数（仅已批准计数）。
    pub fn counts_as_approved(self) -> bool {
        matches!(self, Self::Approved)
    }
}

/// 评论审核判定纯函数，口径按 WP `check_comment()`（`wp-includes/comment.php`，2027-01-01 核对源码后收口）：
/// 1. 命中 `disallowed_keys` → 垃圾（覆盖其余结果；WP 侧由 `wp_check_comment_disallowed_list()`
///    先行判定 spam / trash）；
/// 2. 手动审核开启（`comment_moderation`）→ 待审，豁免与已批准历史都不改变结果
///    （WP 在此开关开启时直接 `return false`，不再往下走）；
/// 3. 外链标签数达 `comment_max_links` 阈值 → 待审；
/// 4. 命中 `moderation_keys` 关键词 → 待审（WP 中关键词检查在豁免分支之前，故豁免不能越过关键词）；
/// 5. `comment_previously_approved` 开启（WP 默认为开）时，作者与邮箱均非空且存在已批准历史 → 通过；
///    作者或邮箱为空、或无已批准历史 → 待审（WP 要求 `'' !== $author && '' !== $email` 才进入豁免分支，
///    不满足时该分支直接返回 false）；
/// 6. 豁免开关关闭 → 通过。
///
/// 入参均已由调用方从站点选项与历史查询中取得，本函数不含 SQL / HTTP。
#[allow(clippy::too_many_arguments)]
pub fn decide_comment_verdict(
    moderation: bool,
    previously_approved: bool,
    has_approved_history: bool,
    has_author_and_email: bool,
    hits_moderation_key: bool,
    max_links: i64,
    link_count: usize,
    hits_disallowed: bool,
) -> CommentVerdict {
    if hits_disallowed {
        return CommentVerdict::Spam;
    }
    let exempt_by_history = previously_approved && has_author_and_email && has_approved_history;
    let needs_review = moderation
        || (max_links > 0 && (link_count as i64) >= max_links)
        || hits_moderation_key
        || (previously_approved && !exempt_by_history);
    if needs_review {
        CommentVerdict::Pending
    } else {
        CommentVerdict::Approved
    }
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

/// 判断评论各字段是否命中任一不允许关键词（对齐 WP `wp_check_comment_disallowed_list`，
/// 子串、大小写不敏感；参与字段含作者 / 邮箱 / 网址 / 内容 / IP / UA）。
pub fn disallowed_key_hit(
    keys: &str,
    author: &str,
    email: &str,
    url: &str,
    content: &str,
    ip: &str,
    agent: &str,
) -> bool {
    let haystack = [author, email, url, content, ip, agent]
        .join("\n")
        .to_ascii_lowercase();
    keys.split(|c: char| c == '\n' || c == ',' || c.is_whitespace())
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .any(|k| haystack.contains(&k.to_ascii_lowercase()))
}

/// 统计评论内容中 `<a ...href` 外链标签数量（对齐 WP `comment_max_links` 的
/// `/<a [^>]*href/i` 计数口径，大小写不敏感；仅统计标签内出现 `href` 的锚点）。
pub fn count_comment_links(content: &str) -> usize {
    let lower = content.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"<a " {
            let tag_end = (i..bytes.len())
                .find(|&j| bytes[j] == b'>')
                .unwrap_or(bytes.len());
            if lower[i..tag_end].contains("href") {
                count += 1;
            }
            i = tag_end;
        } else {
            i += 1;
        }
    }
    count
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
    fn serialize_capabilities_round_trips_through_roles() {
        let roles = vec![
            "editor".to_string(),
            "author".to_string(),
            "editor".to_string(),
        ];
        let serialized = serialize_capabilities(&roles);
        assert_eq!(serialized, "a:2:{s:6:\"editor\";b:1;s:6:\"author\";b:1;}");
        assert_eq!(wp_capability_roles(&serialized), vec!["editor", "author"]);
        assert_eq!(
            wp_capability_roles(&serialize_capabilities(&[])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn role_names_map_to_capability_set() {
        let admin = Capabilities::from_role_names(&["administrator".to_string()]);
        assert!(admin.has(Capability::AccessAdmin));
        assert!(admin.has(Capability::ManageUsers));
        assert!(admin.has(Capability::ManageSettings));

        let empty = Capabilities::from_role_names(&[]);
        assert!(!empty.has(Capability::AccessAdmin));
        assert!(!empty.has(Capability::ManagePosts));
    }

    #[test]
    fn default_role_groups_align_with_wordpress_boundaries() {
        let editor = Capabilities::from_role_names(&["editor".to_string()]);
        assert!(editor.has(Capability::AccessAdmin));
        assert!(editor.has(Capability::ManagePosts));
        assert!(editor.has(Capability::ManageTerms));
        assert!(editor.has(Capability::ManageComments));
        assert!(editor.has(Capability::ManageMedia));
        assert!(!editor.has(Capability::ManageSettings));
        assert!(!editor.has(Capability::ManageUsers));

        let author = Capabilities::from_role_names(&["author".to_string()]);
        assert!(author.has(Capability::AccessAdmin));
        assert!(author.has(Capability::ManagePosts));
        assert!(author.has(Capability::ManageMedia));
        assert!(!author.has(Capability::ManageTerms));
        assert!(!author.has(Capability::ManageComments));
        assert!(!author.has(Capability::ManageUsers));

        let contributor = Capabilities::from_role_names(&["contributor".to_string()]);
        assert!(contributor.has(Capability::AccessAdmin));
        assert!(contributor.has(Capability::ManagePosts));
        assert!(!contributor.has(Capability::ManageMedia));
        assert!(!contributor.has(Capability::ManageTerms));

        let subscriber = Capabilities::from_role_names(&["subscriber".to_string()]);
        assert!(!subscriber.has(Capability::AccessAdmin));
        assert!(!subscriber.has(Capability::ManagePosts));

        let unknown = Capabilities::from_role_names(&["superuser".to_string()]);
        assert!(!unknown.has(Capability::AccessAdmin));
    }

    #[test]
    fn multiple_roles_union_capabilities() {
        let combined =
            Capabilities::from_role_names(&["editor".to_string(), "subscriber".to_string()]);
        assert!(combined.has(Capability::ManageComments));
        assert!(combined.has(Capability::ManageMedia));
        assert!(!combined.has(Capability::ManageUsers));
    }

    #[test]
    fn comment_verdict_moderation_holds_new_comment() {
        assert_eq!(
            decide_comment_verdict(true, true, true, true, false, 0, 0, false),
            CommentVerdict::Pending
        );
    }

    #[test]
    fn comment_verdict_moderation_ignores_history_exemption() {
        // check_comment() 顺序：手动审核开启时一律待审，豁免开关、已批准历史、邮箱是否齐备都不改变结果。
        for previously_approved in [true, false] {
            for has_history in [true, false] {
                for has_author_and_email in [true, false] {
                    assert_eq!(
                        decide_comment_verdict(
                            true,
                            previously_approved,
                            has_history,
                            has_author_and_email,
                            false,
                            0,
                            0,
                            false
                        ),
                        CommentVerdict::Pending,
                        "moderation=true 时必须待审（previously_approved={previously_approved}, \
                         history={has_history}, identity={has_author_and_email}）"
                    );
                }
            }
        }
    }

    #[test]
    fn comment_verdict_moderation_key_hit_holds_comment() {
        assert_eq!(
            decide_comment_verdict(false, true, true, true, true, 0, 0, false),
            CommentVerdict::Pending
        );
    }

    #[test]
    fn comment_verdict_keyword_overrides_history_exemption() {
        // WP 中关键词检查在豁免分支之前，命中关键词时已批准历史不能放行。
        assert_eq!(
            decide_comment_verdict(false, true, true, true, true, 0, 0, false),
            CommentVerdict::Pending
        );
        // 同一历史在无关键词命中时通过，作为上一条的对照基线。
        assert_eq!(
            decide_comment_verdict(false, true, true, true, false, 0, 0, false),
            CommentVerdict::Approved
        );
    }

    #[test]
    fn comment_verdict_returns_when_previously_approved() {
        assert_eq!(
            decide_comment_verdict(false, true, true, true, false, 0, 0, false),
            CommentVerdict::Approved
        );
    }

    #[test]
    fn comment_verdict_holds_fresh_visitor_when_exemption_enabled() {
        // WP 默认 `comment_previously_approved=1`：无已批准历史的新访客入待审。
        assert_eq!(
            decide_comment_verdict(false, true, false, true, false, 0, 0, false),
            CommentVerdict::Pending
        );
        // 豁免开关关闭后，同样无历史的新访客直接通过。
        assert_eq!(
            decide_comment_verdict(false, false, false, true, false, 0, 0, false),
            CommentVerdict::Approved
        );
    }

    #[test]
    fn comment_verdict_holds_when_author_or_email_missing() {
        // WP 要求 author 与 email 均非空才进入豁免分支，缺一即待审（即便有已批准历史）。
        assert_eq!(
            decide_comment_verdict(false, true, true, false, false, 0, 0, false),
            CommentVerdict::Pending
        );
        // 豁免开关关闭时缺邮箱不再影响判定。
        assert_eq!(
            decide_comment_verdict(false, false, true, false, false, 0, 0, false),
            CommentVerdict::Approved
        );
    }

    #[test]
    fn comment_verdict_over_link_limit_is_pending() {
        // 阈值 1，内容含 2 个锚点链接 → 待审。
        assert_eq!(
            decide_comment_verdict(false, true, true, true, false, 1, 2, false),
            CommentVerdict::Pending
        );
        // 阈值 0 关闭检查，2 个链接也通过。
        assert_eq!(
            decide_comment_verdict(false, true, true, true, false, 0, 2, false),
            CommentVerdict::Approved
        );
    }

    #[test]
    fn comment_verdict_disallowed_hit_overrides_to_spam() {
        // 前序判定已通过，disallowed 命中覆盖为垃圾。
        assert_eq!(
            decide_comment_verdict(false, true, true, true, false, 0, 0, true),
            CommentVerdict::Spam
        );
        // 手动审核开启时也照样覆盖为垃圾。
        assert_eq!(
            decide_comment_verdict(true, true, true, true, false, 0, 0, true),
            CommentVerdict::Spam
        );
    }

    #[test]
    fn count_comment_links_counts_anchor_href_tags() {
        let html = r#"see <a href="https://a.test">a</a> and <a href="https://b.test">b</a> plus <a name="x">no href</a>"#;
        assert_eq!(count_comment_links(html), 2);
        assert_eq!(count_comment_links("plain text without anchors"), 0);
    }

    #[test]
    fn disallowed_key_match_covers_all_fields_case_insensitive() {
        assert!(disallowed_key_hit(
            "Viagra",
            "Bob",
            "bob@example.test",
            "",
            "buy viagra now",
            "",
            ""
        ));
        assert!(disallowed_key_hit(
            "casino",
            "Bob",
            "",
            "",
            "safe",
            "203.0.113.7",
            "casino-bot/1.0"
        ));
        assert!(!disallowed_key_hit(
            "spam",
            "Alice",
            "a@example.test",
            "",
            "fine",
            "",
            ""
        ));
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
            email: String::new(),
        }
    }

    #[test]
    fn comment_row_serialization_hides_author_email() {
        // 邮箱仅服务端派生头像用，不进入公开 JSON 响应。
        let mut row = row(1, 0, "甲");
        row.email = "secret@example.com".to_string();
        let json = serde_json::to_string(&row).expect("CommentRow 可序列化");
        assert!(
            !json.contains("email"),
            "公开 JSON 不应含 email 字段：{json}"
        );
        assert!(
            !json.contains("secret@example.com"),
            "公开 JSON 不应泄露邮箱原文"
        );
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
