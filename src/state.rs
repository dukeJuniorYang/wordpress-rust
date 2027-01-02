//! HTTP 装配共享状态，被路由处理器与鉴权/媒体模块共同引用。

use std::path::PathBuf;
use std::sync::Arc;

use crate::auth::AdminAuth;
use crate::mail::Mailer;
use crate::ratelimit::RateLimiter;
use crate::repo::Repo;

/// Axum 全局状态。字段对装配层与处理器可见，构造在 `main.rs` 完成。
#[derive(Clone)]
pub struct AppState {
    pub repo: Arc<dyn Repo>,
    pub auth: Arc<AdminAuth>,
    pub upload_dir: PathBuf,
    /// 可信反向代理 IP 清单（空 = 不信任代理，IP 恒取直连地址）。
    pub trusted_proxies: Vec<String>,
    /// 邮件发送端口；一期缺省为空实现，真实 SMTP 通道后置。
    pub mailer: Arc<dyn Mailer>,
    /// 前台表单限流（评论 / 注册 / 找回密码），进程内固定窗口计数。
    pub limiter: Arc<RateLimiter>,
    /// 回收站文章与垃圾评论的保留天数（`EMPTY_TRASH_DAYS`；0 表示禁用回收站，移入即永久删除）。
    pub empty_trash_days: i64,
}
