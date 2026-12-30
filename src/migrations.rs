//! 启动期数据库版本与自动迁移骨架（F12 工程化收口）。
//!
//! 约定：
//! - 版本表 `{prefix}schema_version` 记录已应用的最高 schema 版本；新库与既有库在启动时对齐到
//!   [`CURRENT_SCHEMA_VERSION`]，不在此重建既有业务数据。
//! - MySQL/MariaDB 生产库按注册的前向迁移脚本逐版本演进；SQLite 仅作开发样例，保留从 JSON 重建机制，
//!   生产不走重建（见 docs/14 Q13）。
//! - 当前基线为 v1，注册的前向迁移列表为空；后续新增迁移按版本号升序追加到 [`MIGRATIONS`]，
//!   并在双侧仓库实现内补对应 DDL。

/// 当前代码库对应的 schema 版本。每次新增不可逆的结构演进时递增。
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

/// 单条已注册前向迁移的元信息；具体 DDL 按后端在仓库实现内执行。
pub struct Migration {
    /// 迁移目标版本号，必须大于上一条且唯一。
    pub version: i64,
    /// 迁移说明（只用于日志与台账，不对外暴露）。
    pub description: &'static str,
}

/// 已注册前向迁移，按版本号升序排列。当前为空：v1 即既有基线。
pub const MIGRATIONS: &[Migration] = &[];

/// 拼接版本表名，沿用业务表前缀。
pub fn version_table(prefix: &str) -> String {
    format!("{prefix}schema_version")
}

/// 计算待应用版本号：`current + 1 ..= target`，按升序返回。
///
/// 既有库首次接入时 `current` 为 0，对齐到基线即视为待应用 v1；已对齐或版本号回退时返回空列表。
pub fn pending_versions(current: i64, target: i64) -> Vec<i64> {
    if current >= target {
        return Vec::new();
    }
    (current + 1..=target).collect()
}

/// MySQL/MariaDB 版本表建表语句。`version` 为主键，`applied_at` 记录应用时间。
pub fn mysql_create_version_table_sql(table: &str) -> String {
    format!(
        r#"
        CREATE TABLE IF NOT EXISTS {table} (
            version BIGINT NOT NULL PRIMARY KEY,
            applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        )
        "#,
        table = table,
    )
}

/// SQLite 版本表建表语句；`applied_at` 以文本占位，开发样例不依赖服务端时间默认值。
pub fn sqlite_create_version_table_sql(table: &str) -> String {
    format!(
        r#"
        CREATE TABLE IF NOT EXISTS {table} (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL DEFAULT ''
        )
        "#,
        table = table,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_versions_follows_baseline_and_idempotency() {
        assert_eq!(pending_versions(0, CURRENT_SCHEMA_VERSION), vec![1]);
        assert_eq!(
            pending_versions(1, CURRENT_SCHEMA_VERSION),
            Vec::<i64>::new()
        );
        assert_eq!(
            pending_versions(2, CURRENT_SCHEMA_VERSION),
            Vec::<i64>::new()
        );
    }

    #[test]
    fn version_table_uses_prefix() {
        assert_eq!(version_table("wp_"), "wp_schema_version");
        assert_eq!(version_table("wp2_"), "wp2_schema_version");
    }
}
