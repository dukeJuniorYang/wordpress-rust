//! 邮件通知通道接缝：SMTP 配置、邮件模型、发送端口与评论通知构建纯函数。
//!
//! 一期不接入真实 SMTP 客户端（外部通道后置）：装配层缺省注入 [`NullMailer`]，
//! 发送调用静默丢弃；[`RecordingMailer`] 供单测捕获发出的邮件。后续接入真实
//! SMTP（如 lettre）时仅需新增 [`Mailer`] 实现，构建器与调用点保持不变。

use crate::error::RepoResult;
use crate::models::CommentVerdict;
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

/// SMTP 连接配置（对齐 WP 插件式 SMTP 设置项）；一期仅持有参数、不建连。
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

    /// 是否配置了可用的 SMTP 主机；一期未配置时不发起任何外发。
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

/// 邮件发送端口：一期由装配层注入空实现，真实 SMTP 实现后置。
#[async_trait::async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, message: &MailMessage) -> RepoResult<()>;
}

/// 空邮件发送器：丢弃所有邮件，通道未配置 / 一期缺省使用。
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
}
