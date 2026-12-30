//! 回归脚本专用的 MySQL/MariaDB 直连执行器（TCP）。
//!
//! 用途：替代回归脚本里的 `docker exec <container> mysql` 调用，消除对 Docker
//! daemon、容器名以及容器内 `mysql`/`mariadb` 客户端符号链接的前置依赖。
//!
//! 连接参数全部来自环境变量（与应用侧口径一致）：
//! - `DB_HOST`（默认 `127.0.0.1`）、`DB_PORT`（默认 `3306`）、`DB_NAME`；
//! - 业务账号 `DB_USER` / `DB_PASSWORD`；
//! - 当未提供业务账号时，回退 root 账号 `DB_ROOT_USER`（默认 `root`）/ `DB_ROOT_PASSWORD`。
//!
//! stdin 接收一条 SQL 文本：
//! - 非 SELECT 语句只执行，不向 stdout 输出；
//! - SELECT 结果逐行输出，列以制表符分隔；
//! - 任何错误写到 stderr 并以非零退出码结束。
//!
//! 本二进制仅供本地 / CI 回归编排使用，不承载业务逻辑。

use std::env;
use std::io::{self, Read};

use sqlx::Row;
use sqlx::mysql::MySqlPool;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let host = env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = env::var("DB_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3306);
    let name = required_var("DB_NAME")?;

    let (user, password) = match (
        env::var("DB_USER").ok().filter(|v| !v.is_empty()),
        env::var("DB_PASSWORD").ok().filter(|v| !v.is_empty()),
    ) {
        (Some(u), Some(p)) => (u, p),
        _ => (
            env::var("DB_ROOT_USER").unwrap_or_else(|_| "root".to_string()),
            env::var("DB_ROOT_PASSWORD").unwrap_or_default(),
        ),
    };

    let url = format!("mysql://{user}:{password}@{host}:{port}/{name}");
    let pool = MySqlPool::connect(&url).await?;

    let mut sql = String::new();
    io::stdin().read_to_string(&mut sql)?;
    let sql = sql.trim().to_string();
    if sql.is_empty() {
        return Ok(());
    }

    let is_select = sql
        .trim_start()
        .chars()
        .take(6)
        .collect::<String>()
        .eq_ignore_ascii_case("select");

    if is_select {
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(&pool)
            .await?;
        for row in rows {
            let mut values = Vec::new();
            for index in 0..row.len() {
                values.push(cell_to_string(&row, index));
            }
            println!("{}", values.join("\t"));
        }
    } else {
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await?;
    }

    Ok(())
}

fn required_var(key: &str) -> anyhow::Result<String> {
    env::var(key).map_err(|_| anyhow::anyhow!("缺少必需环境变量 {key}"))
}

/// 把一列结果值转为字符串；数值 / 文本 / 空值分别容错，供 PowerShell 侧按标量或文本读取。
fn cell_to_string(row: &sqlx::mysql::MySqlRow, index: usize) -> String {
    if let Ok(Some(value)) = row.try_get::<Option<String>, _>(index) {
        return value;
    }
    if let Ok(Some(value)) = row.try_get::<Option<i64>, _>(index) {
        return value.to_string();
    }
    if let Ok(Some(value)) = row.try_get::<Option<i32>, _>(index) {
        return value.to_string();
    }
    if let Ok(Some(value)) = row.try_get::<Option<u64>, _>(index) {
        return value.to_string();
    }
    if let Ok(Some(value)) = row.try_get::<Option<f64>, _>(index) {
        return value.to_string();
    }
    String::new()
}
