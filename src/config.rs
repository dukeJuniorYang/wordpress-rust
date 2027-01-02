use std::env;
use std::path::PathBuf;

use crate::ratelimit::Quota;

/// 评论提交的缺省间隔（秒）：同一 IP 在该窗口内只允许一条，对齐 WP `comment_flood_interval`。
const DEFAULT_COMMENT_FLOOD_INTERVAL_SECS: u64 = 15;
/// 公开注册的缺省配额：同一 IP 10 分钟 5 次。
const DEFAULT_REGISTER_RATE_LIMIT: Quota = Quota::new(600, 5);
/// 找回密码请求的缺省配额：同一 IP 10 分钟 3 次。
const DEFAULT_FORGOT_RATE_LIMIT: Quota = Quota::new(600, 3);
/// 回收站 / 垃圾评论的保留天数，对齐 WP `EMPTY_TRASH_DAYS`（默认 30 天；
/// `0` 表示禁用回收站——后台「移入回收站」直接永久删除，与 `wp_trash_post()` 一致）。
const DEFAULT_EMPTY_TRASH_DAYS: i64 = 30;

/// 数据库后端类型。SQLite 样例库与 MySQL/MariaDB 双侧适配器均已接通，由配置识别后端。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DatabaseBackend {
    Sqlite,
    MySql,
    MariaDb,
}

/// MySQL/MariaDB 连接池缺省上限：单实例、连接仅在短查询期间持有，缺省 10 留足 DB 连接余量。
const DEFAULT_POOL_MAX_CONNECTIONS: u32 = 10;
/// 从连接池获取连接的缺省超时（秒）：短于 sqlx 30s 默认，排队时快速失败而非挂起请求。
const DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS: u64 = 5;

impl DatabaseBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            DatabaseBackend::Sqlite => "sqlite",
            DatabaseBackend::MySql => "mysql",
            DatabaseBackend::MariaDb => "mariadb",
        }
    }
}

/// 应用配置。数据库凭据只从环境变量或本地配置读取，不写入代码仓库和日志。
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub backend: DatabaseBackend,
    #[allow(dead_code)]
    pub database_url: Option<String>,
    #[allow(dead_code)]
    pub db_host: Option<String>,
    #[allow(dead_code)]
    pub db_name: Option<String>,
    #[allow(dead_code)]
    pub db_user: Option<String>,
    #[allow(dead_code)]
    pub db_password: Option<String>,
    pub table_prefix: String,
    pub bind_addr: String,
    /// 上传文件根目录，默认相对当前工作目录的 `uploads/`，对应 URL `/wp-content/uploads/`。
    pub upload_dir: PathBuf,
    /// 日志 / 崩溃记录落盘目录，默认相对当前工作目录的 `logs/`。
    pub log_dir: PathBuf,
    /// MySQL/MariaDB 连接池最大连接数，缺省 [`DEFAULT_POOL_MAX_CONNECTIONS`]；`DB_POOL_MAX_CONN` 可覆盖。
    pub db_pool_max_connections: u32,
    /// 从连接池获取连接的超时（秒），缺省 [`DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS`]；`DB_POOL_ACQUIRE_TIMEOUT` 可覆盖。
    pub db_pool_acquire_timeout_secs: u64,
    /// 可信反向代理 IP 清单（逗号分隔，精确匹配）；为空表示不信任任何代理，IP 恒取直连地址。
    pub trusted_proxies: Vec<String>,
    /// 评论提交限流配额（同一 IP 的窗口与次数），`COMMENT_FLOOD_INTERVAL_SECS` 可覆盖窗口。
    pub comment_flood_interval_secs: u64,
    /// 公开注册限流配额，`REGISTER_RATE_LIMIT="次数/窗口秒"` 可覆盖。
    pub register_rate_limit: Quota,
    /// 找回密码请求限流配额，`FORGOT_RATE_LIMIT="次数/窗口秒"` 可覆盖。
    pub forgot_rate_limit: Quota,
    /// 回收站文章与垃圾评论的保留天数，`EMPTY_TRASH_DAYS` 可覆盖；
    /// `0` 表示禁用回收站（移入即永久删除，自动清理无事可做）。
    pub empty_trash_days: i64,
}

impl AppConfig {
    /// 从环境变量读取配置。
    ///
    /// 兼容来源：
    /// - `DATABASE_URL` / `MYSQL_URL`：完整连接串；
    /// - `DB_HOST`、`DB_NAME`、`DB_USER`、`DB_PASSWORD`：WordPress `wp-config.php` 常量对应项；
    /// - `WP_TABLE_PREFIX`：对应 `$table_prefix`，默认 `wp_`。
    ///
    /// 当完整连接串缺失且主机/库名/账号/密码任一缺失时，回退到 SQLite 样例库。
    pub fn load() -> anyhow::Result<Self> {
        let database_url = env::var("DATABASE_URL")
            .or_else(|_| env::var("MYSQL_URL"))
            .ok()
            .filter(|value| !value.is_empty());

        let db_host = env::var("DB_HOST").ok().filter(|value| !value.is_empty());
        let db_name = env::var("DB_NAME").ok().filter(|value| !value.is_empty());
        let db_user = env::var("DB_USER").ok().filter(|value| !value.is_empty());
        let db_password = env::var("DB_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty());

        let prefix = env::var("WP_TABLE_PREFIX")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "wp_".to_string());
        let bind_addr = env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
        let upload_dir = env::var("WP_UPLOAD_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("uploads"));
        let log_dir = env::var("WP_LOG_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("logs"));

        let db_pool_max_connections = env::var("DB_POOL_MAX_CONN")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_POOL_MAX_CONNECTIONS);
        let db_pool_acquire_timeout_secs = env::var("DB_POOL_ACQUIRE_TIMEOUT")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS);

        let trusted_proxies = env::var("TRUSTED_PROXIES")
            .ok()
            .map(|value| {
                value
                    .split(',')
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let backend = resolve_backend(
            database_url.as_deref(),
            db_host.as_deref(),
            db_name.as_deref(),
            db_user.as_deref(),
            db_password.as_deref(),
        );

        let comment_flood_interval_secs = env::var("COMMENT_FLOOD_INTERVAL_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_COMMENT_FLOOD_INTERVAL_SECS);
        let register_rate_limit = env::var("REGISTER_RATE_LIMIT")
            .ok()
            .and_then(|value| Quota::parse(&value))
            .unwrap_or(DEFAULT_REGISTER_RATE_LIMIT);
        let forgot_rate_limit = env::var("FORGOT_RATE_LIMIT")
            .ok()
            .and_then(|value| Quota::parse(&value))
            .unwrap_or(DEFAULT_FORGOT_RATE_LIMIT);
        let empty_trash_days = env::var("EMPTY_TRASH_DAYS")
            .ok()
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_EMPTY_TRASH_DAYS)
            .max(0);

        Ok(Self {
            backend,
            database_url,
            db_host,
            db_name,
            db_user,
            db_password,
            table_prefix: normalize_prefix(&prefix),
            bind_addr,
            upload_dir,
            log_dir,
            db_pool_max_connections,
            db_pool_acquire_timeout_secs,
            trusted_proxies,
            comment_flood_interval_secs,
            register_rate_limit,
            forgot_rate_limit,
            empty_trash_days,
        })
    }

    /// 拼接 WP 表名。例如前缀 `wp_` + `posts` => `wp_posts`。
    pub fn table(&self, base: &str) -> String {
        format!("{}{}", self.table_prefix, base)
    }

    /// 组装 MySQL/MariaDB 连接串；仅在分片配置完整时使用。
    #[allow(dead_code)]
    pub fn mysql_url(&self) -> Option<String> {
        if let Some(url) = self.database_url.as_deref() {
            return Some(url.to_string());
        }

        let host = self.db_host.as_deref()?;
        let name = self.db_name.as_deref()?;
        let user = self.db_user.as_deref()?;
        let password = self.db_password.as_deref()?;
        let host = host.strip_prefix("mysql://").unwrap_or(host);
        let host = host.strip_prefix("mariadb://").unwrap_or(host);
        let host = host.split(':').next().unwrap_or(host).to_string();
        Some(format!("mysql://{user}:{password}@{host}:3306/{name}"))
    }

    /// 是否具备可直连真实 MySQL/MariaDB 的配置。
    #[allow(dead_code)]
    pub fn has_real_database(&self) -> bool {
        match self.backend {
            DatabaseBackend::Sqlite => false,
            DatabaseBackend::MySql | DatabaseBackend::MariaDb => true,
        }
    }
}

fn resolve_backend(
    database_url: Option<&str>,
    host: Option<&str>,
    name: Option<&str>,
    user: Option<&str>,
    password: Option<&str>,
) -> DatabaseBackend {
    if let Some(url) = database_url {
        if url.starts_with("mysql://") || url.starts_with("mysql+") {
            return DatabaseBackend::MySql;
        }
        if url.starts_with("mariadb://") || url.starts_with("mariadb+") {
            return DatabaseBackend::MariaDb;
        }
        if url.starts_with("sqlite:") {
            return DatabaseBackend::Sqlite;
        }
    }

    // 分片配置必须四项同时存在，避免使用默认账号或半套配置直连真实库。
    if host.is_some() && name.is_some() && user.is_some() && password.is_some() {
        // MySQL 与 MariaDB 协议兼容；后续连接串可按后端分别组装。
        return DatabaseBackend::MySql;
    }

    DatabaseBackend::Sqlite
}

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        "wp_".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_table_name_with_prefix() {
        let config = AppConfig {
            backend: DatabaseBackend::Sqlite,
            database_url: None,
            db_host: None,
            db_name: None,
            db_user: None,
            db_password: None,
            table_prefix: "wp_".to_string(),
            bind_addr: "127.0.0.1:8080".to_string(),
            upload_dir: PathBuf::from("uploads"),
            log_dir: PathBuf::from("logs"),
            db_pool_max_connections: DEFAULT_POOL_MAX_CONNECTIONS,
            db_pool_acquire_timeout_secs: DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS,
            trusted_proxies: Vec::new(),
            comment_flood_interval_secs: DEFAULT_COMMENT_FLOOD_INTERVAL_SECS,
            register_rate_limit: DEFAULT_REGISTER_RATE_LIMIT,
            forgot_rate_limit: DEFAULT_FORGOT_RATE_LIMIT,
            empty_trash_days: DEFAULT_EMPTY_TRASH_DAYS,
        };

        assert_eq!(config.table("posts"), "wp_posts");
    }

    #[test]
    fn falls_back_to_sqlite_without_full_real_database_config() {
        let backend = resolve_backend(None, Some("127.0.0.1"), None, Some("wp"), Some("secret"));
        assert_eq!(backend, DatabaseBackend::Sqlite);
    }

    #[test]
    fn recognizes_mysql_url() {
        let backend = resolve_backend(
            Some("mysql://wp:secret@127.0.0.1:3306/wordpress"),
            None,
            None,
            None,
            None,
        );
        assert_eq!(backend, DatabaseBackend::MySql);
    }

    #[test]
    fn mysql_url_prefers_full_connection_string_and_accepts_host_with_port() {
        let config = AppConfig {
            backend: DatabaseBackend::MySql,
            database_url: Some("mysql://wp:secret@db.example.test:3307/wordpress".to_string()),
            db_host: Some("127.0.0.1".to_string()),
            db_name: Some("fallback".to_string()),
            db_user: Some("fallback".to_string()),
            db_password: Some("fallback".to_string()),
            table_prefix: "wp_".to_string(),
            bind_addr: "127.0.0.1:8080".to_string(),
            upload_dir: PathBuf::from("uploads"),
            log_dir: PathBuf::from("logs"),
            db_pool_max_connections: DEFAULT_POOL_MAX_CONNECTIONS,
            db_pool_acquire_timeout_secs: DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS,
            trusted_proxies: Vec::new(),
            comment_flood_interval_secs: DEFAULT_COMMENT_FLOOD_INTERVAL_SECS,
            register_rate_limit: DEFAULT_REGISTER_RATE_LIMIT,
            forgot_rate_limit: DEFAULT_FORGOT_RATE_LIMIT,
            empty_trash_days: DEFAULT_EMPTY_TRASH_DAYS,
        };
        assert_eq!(
            config.mysql_url(),
            Some("mysql://wp:secret@db.example.test:3307/wordpress".to_string())
        );

        let sharded = AppConfig {
            backend: DatabaseBackend::MySql,
            database_url: None,
            db_host: Some("db.example.test:3307".to_string()),
            db_name: Some("wordpress".to_string()),
            db_user: Some("wp".to_string()),
            db_password: Some("secret".to_string()),
            table_prefix: "wp_".to_string(),
            bind_addr: "127.0.0.1:8080".to_string(),
            upload_dir: PathBuf::from("uploads"),
            log_dir: PathBuf::from("logs"),
            db_pool_max_connections: DEFAULT_POOL_MAX_CONNECTIONS,
            db_pool_acquire_timeout_secs: DEFAULT_POOL_ACQUIRE_TIMEOUT_SECS,
            trusted_proxies: Vec::new(),
            comment_flood_interval_secs: DEFAULT_COMMENT_FLOOD_INTERVAL_SECS,
            register_rate_limit: DEFAULT_REGISTER_RATE_LIMIT,
            forgot_rate_limit: DEFAULT_FORGOT_RATE_LIMIT,
            empty_trash_days: DEFAULT_EMPTY_TRASH_DAYS,
        };
        assert_eq!(
            sharded.mysql_url(),
            Some("mysql://wp:secret@db.example.test:3306/wordpress".to_string())
        );
    }
}
