//! 邮件通知通道：SMTP 配置、邮件模型、发送端口与评论通知构建纯函数。
//!
//! 发送端口 [`Mailer`] 提供三种实现：[`NullMailer`]（静默丢弃，未配置或缺省）、
//! [`RecordingMailer`]（单测捕获）、[`SmtpMailer`]（真实 SMTP 外发，按配置装配）。
//! 未配置 `SMTP_HOST` 时不发起任何外发；真实投递链路的端到端联调由部署环境提供。

use crate::error::{RepoError, RepoResult};
use crate::models::{CommentNotifyTargets, CommentVerdict};
use lettre::{
    Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use std::env;
use std::sync::{Arc, Mutex};

/// SMTP 加密方式：不加密 / TLS 显式升级 / 隐式 SSL。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmtpEncryption {
    None,
    StartTls,
    Ssl,
}

impl SmtpEncryption {
    /// 由环境变量归一化；空值回退 [`SmtpEncryption::StartTls`]（587 常用口径）。
    pub fn from_env(value: Option<&str>) -> Self {
        match value.map(str::trim).unwrap_or_default() {
            "none" | "off" => Self::None,
            "ssl" | "implicit" | "465" => Self::Ssl,
            _ => Self::StartTls,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::StartTls => "starttls",
            Self::Ssl => "ssl",
        }
    }
}

/// SMTP 连接配置（对齐 WP 插件式 SMTP 设置项）；由 [`SmtpMailer`] 据此建立连接。
#[derive(Clone, Debug)]
pub struct MailConfig {
    /// SMTP 主机；为空表示通道未启用，装配层回退 [`NullMailer`]。
    pub host: Option<String>,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub encryption: SmtpEncryption,
    pub from_address: String,
    pub from_name: String,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            host: None,
            port: 587,
            username: None,
            password: None,
            encryption: SmtpEncryption::StartTls,
            from_address: String::new(),
            from_name: String::new(),
        }
    }
}

impl MailConfig {
    /// 从环境变量读取 SMTP 参数：`SMTP_HOST` / `SMTP_PORT` / `SMTP_USER` /
    /// `SMTP_PASSWORD` / `SMTP_ENCRYPTION` / `SMTP_FROM_ADDRESS` / `SMTP_FROM_NAME`。
    pub fn from_env() -> Self {
        let host = env::var("SMTP_HOST")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let port = env::var("SMTP_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(587);
        let username = env::var("SMTP_USER")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let password = env::var("SMTP_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty());
        let encryption = SmtpEncryption::from_env(env::var("SMTP_ENCRYPTION").ok().as_deref());
        let from_address = env::var("SMTP_FROM_ADDRESS").unwrap_or_default();
        let from_name = env::var("SMTP_FROM_NAME").unwrap_or_default();
        Self {
            host,
            port,
            username,
            password,
            encryption,
            from_address,
            from_name,
        }
    }

    /// 是否配置了可用的 SMTP 主机；未配置时不发起任何外发。
    pub fn enabled(&self) -> bool {
        self.host.is_some()
    }
}

/// 一封待发邮件；收件人 / 主题 / 正文均已由构建器组装，不含敏感站点凭据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailMessage {
    pub to: String,
    pub subject: String,
    pub body: String,
}

/// 评论通知类别：按评论判定结果与站点开关决定是否发信、发哪一类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationKind {
    /// 新评论已批准，通知管理员。
    Approved,
    /// 评论进入待审，通知管理员。
    Moderation,
}

/// 评论通知决策纯函数：垃圾评论不通知；已批准看 `comments_notify`，待审看 `moderation_notify`。
///
/// 对齐 WP `comments_notify`（新评论通知管理员）与 `moderation_notify`（待审通知管理员）口径。
pub fn comment_notification_kind(
    verdict: CommentVerdict,
    comments_notify: bool,
    moderation_notify: bool,
) -> Option<NotificationKind> {
    match verdict {
        CommentVerdict::Approved if comments_notify => Some(NotificationKind::Approved),
        CommentVerdict::Pending if moderation_notify => Some(NotificationKind::Moderation),
        _ => None,
    }
}

/// 邮件发送端口：装配层按 SMTP 配置注入真实或空实现。
#[async_trait::async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, message: &MailMessage) -> RepoResult<()>;
}

/// 空邮件发送器：丢弃所有邮件，通道未配置或缺省使用。
#[derive(Clone, Debug, Default)]
pub struct NullMailer;

#[async_trait::async_trait]
impl Mailer for NullMailer {
    async fn send(&self, _message: &MailMessage) -> RepoResult<()> {
        Ok(())
    }
}

/// 记录型发送器：把邮件压入共享向量，供单测断言；不实际外发。
#[derive(Clone, Debug, Default)]
pub struct RecordingMailer {
    inner: Arc<Mutex<Vec<MailMessage>>>,
}

impl RecordingMailer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已捕获的邮件快照（按发送顺序）。
    pub fn messages(&self) -> Vec<MailMessage> {
        self.inner
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Mailer for RecordingMailer {
    async fn send(&self, message: &MailMessage) -> RepoResult<()> {
        if let Ok(mut guard) = self.inner.lock() {
            guard.push(message.clone());
        }
        Ok(())
    }
}

/// 真实 SMTP 发送器：按 [`MailConfig`] 建立异步 SMTP 连接并外发邮件。
///
/// 仅在 [`MailConfig::enabled`] 为真时由装配层构造；连接 / 认证 / 投递失败归一为
/// [`RepoError::Internal`]。本地无真实 SMTP 服务器时不做端到端外发验收。
pub struct SmtpMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from_address: String,
    from_name: String,
}

impl SmtpMailer {
    pub fn new(config: &MailConfig) -> RepoResult<Self> {
        let host = config
            .host
            .clone()
            .ok_or_else(|| RepoError::InvalidInput("SMTP 主机未配置".to_string()))?;
        let mut builder = match config.encryption {
            SmtpEncryption::Ssl => AsyncSmtpTransport::<Tokio1Executor>::relay(&host)
                .map_err(|e| RepoError::Internal(e.into()))?,
            SmtpEncryption::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host)
                .map_err(|e| RepoError::Internal(e.into()))?,
            SmtpEncryption::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host),
        };
        builder = builder.port(config.port);
        if let (Some(username), Some(password)) = (&config.username, &config.password) {
            builder = builder.credentials(Credentials::new(username.clone(), password.clone()));
        }
        Ok(Self {
            transport: builder.build(),
            from_address: config.from_address.clone(),
            from_name: config.from_name.clone(),
        })
    }
}

#[async_trait::async_trait]
impl Mailer for SmtpMailer {
    async fn send(&self, message: &MailMessage) -> RepoResult<()> {
        let from_addr: Address = self
            .from_address
            .parse()
            .map_err(|e| RepoError::InvalidInput(format!("发件人地址非法：{e}")))?;
        let to_addr: Address = message
            .to
            .parse()
            .map_err(|e| RepoError::InvalidInput(format!("收件人地址非法：{e}")))?;
        let from = Mailbox::new(
            match self.from_name.is_empty() {
                true => None,
                false => Some(self.from_name.clone()),
            },
            from_addr,
        );
        let to = Mailbox::new(None, to_addr);
        let email = Message::builder()
            .from(from)
            .to(to)
            .subject(&message.subject)
            .header(ContentType::TEXT_PLAIN)
            .body(message.body.clone())
            .map_err(|e| RepoError::Internal(e.into()))?;
        self.transport
            .send(email)
            .await
            .map_err(|e| RepoError::Internal(anyhow::anyhow!("SMTP 投递失败：{e}")))?;
        Ok(())
    }
}

fn escape_mail_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 构建「新评论已发布」管理员通知邮件。
///
/// 收件人由调用方传入（站点 `admin_email`）；为空时调用方不应构造邮件。
pub fn build_comment_approved_notify(
    site_title: &str,
    post_title: &str,
    comment_author: &str,
    comment_content: &str,
    post_url: &str,
    recipient: &str,
) -> MailMessage {
    let subject = format!("[{}] 新评论：{}", site_title, post_title);
    let body = format!(
        "站点「{site_title}」的文章《{post_title}》收到一条新评论。\n\n\
         评论作者：{author}\n\
         评论内容：\n{content}\n\n\
         文章链接：{post_url}\n",
        site_title = escape_mail_text(site_title),
        post_title = escape_mail_text(post_title),
        author = escape_mail_text(comment_author),
        content = escape_mail_text(comment_content),
        post_url = escape_mail_text(post_url),
    );
    MailMessage {
        to: recipient.to_string(),
        subject,
        body,
    }
}

/// 构建「评论待审」管理员通知邮件。
pub fn build_comment_moderation_notify(
    site_title: &str,
    post_title: &str,
    comment_author: &str,
    comment_content: &str,
    post_url: &str,
    recipient: &str,
) -> MailMessage {
    let subject = format!("[{}] 待审评论：{}", site_title, post_title);
    let body = format!(
        "站点「{site_title}」的文章《{post_title}》有一条评论待审核。\n\n\
         评论作者：{author}\n\
         评论内容：\n{content}\n\n\
         文章链接：{post_url}\n请进入后台评论管理审核该评论。\n",
        site_title = escape_mail_text(site_title),
        post_title = escape_mail_text(post_title),
        author = escape_mail_text(comment_author),
        content = escape_mail_text(comment_content),
        post_url = escape_mail_text(post_url),
    );
    MailMessage {
        to: recipient.to_string(),
        subject,
        body,
    }
}

/// 评论通过后的作者通知收件人（对齐 WP `wp_notify_postauthor()`）。
///
/// 收件人集合是文章作者 + 父评论作者，按顺序去空、去重、并跳过评论者本人；
/// 第二项布尔值表示「这是对父评论的回复」（父评论作者收「新回复」，文章作者收「新评论」）。
pub fn comment_author_recipients(targets: &CommentNotifyTargets) -> Vec<(String, bool)> {
    let commenter = targets.commenter_email.trim().to_lowercase();
    let mut recipients: Vec<(String, bool)> = Vec::new();
    for (raw, is_reply) in [
        (targets.post_author_email.as_str(), false),
        (targets.parent_author_email.as_str(), true),
    ] {
        let email = raw.trim();
        if email.is_empty() || email.to_lowercase() == commenter {
            continue;
        }
        if recipients
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(email))
        {
            continue;
        }
        recipients.push((email.to_string(), is_reply));
    }
    recipients
}

/// 构建「您的文章有评论 / 您的评论有新回复」通知邮件（G-14）。
///
/// 收件人为文章作者或父评论作者，由 [`comment_author_recipients()`] 选定。
pub fn build_comment_author_notify(
    site_title: &str,
    post_title: &str,
    comment_author: &str,
    comment_content: &str,
    post_url: &str,
    recipient: &str,
    is_reply: bool,
) -> MailMessage {
    let subject = match is_reply {
        true => format!("[{}] 您的评论有新回复：{}", site_title, post_title),
        false => format!("[{}] 您的文章有新评论：{}", site_title, post_title),
    };
    let lead = match is_reply {
        true => "您在下面这篇文章的评论收到了一条新回复。",
        false => "您的文章收到了一条新评论。",
    };
    let body = format!(
        "站点「{site_title}」的文章《{post_title}》{lead}\n\n\
         评论作者：{author}\n\
         评论内容：\n{content}\n\n\
         文章链接：{post_url}\n",
        site_title = escape_mail_text(site_title),
        post_title = escape_mail_text(post_title),
        lead = lead,
        author = escape_mail_text(comment_author),
        content = escape_mail_text(comment_content),
        post_url = escape_mail_text(post_url),
    );
    MailMessage {
        to: recipient.to_string(),
        subject,
        body,
    }
}

/// 构建「新用户注册」管理员通知邮件（G-14，对齐 WP `wp_new_user_notification( …, 'admin' )`）。
///
/// 收件人为站点 `admin_email`；为空时调用方不应构造邮件。
pub fn build_new_user_notify(
    site_title: &str,
    user_login: &str,
    user_email: &str,
    admin_url: &str,
    recipient: &str,
) -> MailMessage {
    let subject = format!("[{}] 新用户注册：{}", site_title, user_login);
    let body = format!(
        "站点「{site_title}」有新用户注册。\n\n\
         用户名：{login}\n\
         邮箱：{email}\n\n\
         用户管理：{admin_url}\n",
        site_title = escape_mail_text(site_title),
        login = escape_mail_text(user_login),
        email = escape_mail_text(user_email),
        admin_url = escape_mail_text(admin_url),
    );
    MailMessage {
        to: recipient.to_string(),
        subject,
        body,
    }
}

/// 构建「找回密码」通知邮件：收件人由调用方传入，正文含一次性重置链接。
pub fn build_reset_password_notify(
    site_title: &str,
    reset_url: &str,
    recipient: &str,
) -> MailMessage {
    let subject = format!("[{}] 找回密码", site_title);
    let body = format!(
        "站点「{site_title}」收到找回密码请求。\n\n\
         如系本人操作，请访问下面的链接设置新密码：\n{reset_url}\n\n\
         该链接仅在有效期内有效，使用后即失效。\n\
         如非本人操作，可忽略本邮件，账号密码保持不变。\n",
        site_title = escape_mail_text(site_title),
        reset_url = escape_mail_text(reset_url),
    );
    MailMessage {
        to: recipient.to_string(),
        subject,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_notify_selected_when_switch_on() {
        let kind = comment_notification_kind(CommentVerdict::Approved, true, true);
        assert_eq!(kind, Some(NotificationKind::Approved));
    }

    #[test]
    fn moderation_notify_selected_when_switch_on() {
        let kind = comment_notification_kind(CommentVerdict::Pending, true, true);
        assert_eq!(kind, Some(NotificationKind::Moderation));
    }

    #[test]
    fn spam_never_notifies() {
        assert_eq!(
            comment_notification_kind(CommentVerdict::Spam, true, true),
            None
        );
    }

    #[test]
    fn disabled_switch_suppresses_notification() {
        assert_eq!(
            comment_notification_kind(CommentVerdict::Approved, false, true),
            None
        );
        assert_eq!(
            comment_notification_kind(CommentVerdict::Pending, true, false),
            None
        );
    }

    #[test]
    fn approved_mail_carries_recipient_and_fields() {
        let mail = build_comment_approved_notify(
            "演示站点",
            "第一篇文章",
            "张三",
            "写得不错",
            "https://example.test/posts/first",
            "admin@example.test",
        );
        assert_eq!(mail.to, "admin@example.test");
        assert!(mail.subject.contains("第一篇文章"));
        assert!(mail.body.contains("张三"));
        assert!(mail.body.contains("写得不错"));
    }

    #[test]
    fn moderation_mail_marks_pending_review() {
        let mail = build_comment_moderation_notify(
            "演示站点",
            "第一篇文章",
            "李四",
            "待审内容",
            "https://example.test/posts/first",
            "admin@example.test",
        );
        assert!(mail.subject.contains("待审"));
        assert!(mail.body.contains("待审核"));
    }

    #[test]
    fn reset_mail_carries_recipient_and_link() {
        let mail = build_reset_password_notify(
            "演示站点",
            "https://example.test/reset-password?token=abc123",
            "reader@example.test",
        );
        assert_eq!(mail.to, "reader@example.test");
        assert!(mail.subject.contains("找回密码"));
        assert!(mail.body.contains("abc123"));
        assert!(mail.body.contains("演示站点"));
    }

    #[tokio::test]
    async fn recording_mailer_captures_sent_messages() {
        let mailer = RecordingMailer::new();
        let msg = MailMessage {
            to: "admin@example.test".to_string(),
            subject: "s".to_string(),
            body: "b".to_string(),
        };
        mailer.send(&msg).await.expect("发送不应失败");
        let captured = mailer.messages();
        assert_eq!(captured, vec![msg]);
    }

    #[test]
    fn encryption_normalizes_known_values() {
        assert_eq!(SmtpEncryption::from_env(Some("ssl")), SmtpEncryption::Ssl);
        assert_eq!(SmtpEncryption::from_env(Some("none")), SmtpEncryption::None);
        assert_eq!(SmtpEncryption::from_env(None), SmtpEncryption::StartTls);
    }

    #[test]
    fn smtp_mailer_rejects_missing_host() {
        let cfg = MailConfig::default();
        assert!(matches!(
            SmtpMailer::new(&cfg),
            Err(RepoError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn smtp_mailer_builds_with_relay_config() {
        let cfg = MailConfig {
            host: Some("smtp.example.test".to_string()),
            port: 587,
            username: Some("user".to_string()),
            password: Some("secret".to_string()),
            encryption: SmtpEncryption::StartTls,
            from_address: "admin@example.test".to_string(),
            from_name: "站点管理员".to_string(),
        };
        assert!(SmtpMailer::new(&cfg).is_ok());
    }

    #[tokio::test]
    async fn smtp_mailer_rejects_invalid_recipient_before_connect() {
        let cfg = MailConfig {
            host: Some("smtp.example.test".to_string()),
            from_address: "admin@example.test".to_string(),
            ..Default::default()
        };
        let mailer = SmtpMailer::new(&cfg).expect("配置合法时构造应成功");
        let msg = MailMessage {
            to: "not-an-email".to_string(),
            subject: "s".to_string(),
            body: "b".to_string(),
        };
        assert!(matches!(
            mailer.send(&msg).await,
            Err(RepoError::InvalidInput(_))
        ));
    }

    #[test]
    fn comment_author_recipients_dedupes_and_skips_commenter() {
        let targets = CommentNotifyTargets {
            post_author_email: "author@example.test".into(),
            parent_author_email: "parent@example.test".into(),
            commenter_email: "commenter@example.test".into(),
            comment_parent: 7,
        };
        let recipients = comment_author_recipients(&targets);
        assert_eq!(
            recipients,
            vec![
                ("author@example.test".to_string(), false),
                ("parent@example.test".to_string(), true),
            ]
        );

        // 评论者本人是文章作者：跳过文章作者，只留父评论作者。
        let self_post = CommentNotifyTargets {
            post_author_email: "same@example.test".into(),
            parent_author_email: "author@example.test".into(),
            commenter_email: "SAME@example.test".into(),
            comment_parent: 3,
        };
        assert_eq!(
            comment_author_recipients(&self_post),
            vec![("author@example.test".to_string(), true)]
        );

        // 文章作者与父评论作者同一人：只发一封「新评论」。
        let same = CommentNotifyTargets {
            post_author_email: "author@example.test".into(),
            parent_author_email: "AUTHOR@example.test".into(),
            commenter_email: "c@example.test".into(),
            comment_parent: 1,
        };
        assert_eq!(
            comment_author_recipients(&same),
            vec![("author@example.test".to_string(), false)]
        );

        // 没有父评论且作者邮箱为空：没有收件人。
        let empty = CommentNotifyTargets {
            post_author_email: "  ".into(),
            parent_author_email: String::new(),
            commenter_email: "c@example.test".into(),
            comment_parent: 0,
        };
        assert!(comment_author_recipients(&empty).is_empty());
    }

    #[test]
    fn comment_author_notify_distinguishes_reply_from_new_comment() {
        let reply = build_comment_author_notify(
            "示例站点",
            "标题",
            "回复者",
            "回复内容",
            "http://localhost/posts/x",
            "parent@example.test",
            true,
        );
        assert_eq!(reply.subject, "[示例站点] 您的评论有新回复：标题");
        assert!(reply.body.contains("收到了一条新回复"));
        assert_eq!(reply.to, "parent@example.test");

        let fresh = build_comment_author_notify(
            "示例站点",
            "标题 & <>",
            "评论者",
            "<b>内容</b>",
            "http://localhost/posts/x",
            "author@example.test",
            false,
        );
        assert_eq!(fresh.subject, "[示例站点] 您的文章有新评论：标题 & <>");
        assert!(fresh.body.contains("您的文章收到了一条新评论"));
        assert!(!fresh.body.contains("<b>内容</b>"), "正文需转义");
        assert!(fresh.body.contains("&lt;b&gt;内容&lt;/b&gt;"));
    }

    #[test]
    fn new_user_notify_carries_login_and_admin_url() {
        let mail = build_new_user_notify(
            "示例站点",
            "newbie",
            "newbie@example.test",
            "http://localhost/admin/users",
            "admin@example.test",
        );
        assert_eq!(mail.to, "admin@example.test");
        assert_eq!(mail.subject, "[示例站点] 新用户注册：newbie");
        assert!(mail.body.contains("用户名：newbie"));
        assert!(mail.body.contains("邮箱：newbie@example.test"));
        assert!(mail.body.contains("http://localhost/admin/users"));
    }
}
