//! 回收站与垃圾评论的自动清理：对齐 WP `EMPTY_TRASH_DAYS` 的请求触发口径。
//!
//! `EMPTY_TRASH_DAYS` 的 `0` 语义与 WP 一致——禁用回收站（`wp_trash_post()` 直接永久删除），
//! 因此 `0` 时没有回收站内容可清理，中间件与手动入口都直接跳过。
//!
//! WP 的 `wp_scheduled_delete` 同样挂在 `wp-cron` 上，由请求顺带触发；这里沿用
//! [`crate::publish_tick`] 的做法——收到请求时判断距上次清理是否已过间隔，过了就
//! 把超期的 `trash` 文章与 `spam` 评论永久删除，然后继续处理该请求。不另起常驻线程。
//!
//! 失败不影响请求本身：清理报错只记 warn 日志，请求照常放行。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};

use crate::state::AppState;

/// 清理节流间隔（毫秒）：WP 的 `wp_scheduled_delete` 是每天一次，这里取 1 小时，
/// 既能及时释放空间，也不会让每个请求都查一次库。
pub const SWEEP_INTERVAL_MS: u64 = 60 * 60 * 1000;

/// 上次清理的毫秒时间戳；0 表示本进程尚未跑过。
static LAST_SWEEP_MS: AtomicU64 = AtomicU64::new(0);

/// 判断本次请求是否需要触发清理（纯函数，便于单测确定性断言）。
pub fn sweep_due(last_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    last_ms == 0 || now_ms.saturating_sub(last_ms) >= interval_ms
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 请求级清理中间件：节流通过时删除超期的回收站文章、垃圾评论与垃圾箱评论。
pub async fn sweep_tick(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let days = state.empty_trash_days;
    if days <= 0 {
        // `EMPTY_TRASH_DAYS=0` 表示回收站被禁用（移入即永久删除，不会产生 `trash` 状态），
        // 不存在可清理的回收站内容，直接放行。
        return next.run(req).await;
    }
    let now = now_millis();
    let last = LAST_SWEEP_MS.load(Ordering::Relaxed);
    if sweep_due(last, now, SWEEP_INTERVAL_MS)
        && LAST_SWEEP_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Err(error) = sweep(&state, days).await
    {
        tracing::warn!(error = %error, days, "回收站自动清理失败，本次跳过");
    }
    next.run(req).await
}

/// 执行一轮清理，返回是否真的删了东西（便于测试断言）。
pub async fn sweep(state: &AppState, days: i64) -> Result<(usize, i64), String> {
    let trash_ids = state
        .repo
        .list_expired_trash_ids(days)
        .await
        .map_err(|error| error.to_string())?;
    let mut removed = 0usize;
    for id in &trash_ids {
        // 单条失败不阻断整轮：记日志继续删下一条，避免一条脏数据卡住清理。
        if let Err(error) = state.repo.delete_post_permanently(*id).await {
            tracing::warn!(post_id = *id, error = %error, "回收站自动清理：单条永久删除失败");
            continue;
        }
        removed += 1;
    }
    let junk = state
        .repo
        .delete_expired_junk_comments(days)
        .await
        .map_err(|error| error.to_string())?;
    if removed > 0 || junk > 0 {
        tracing::info!(
            posts = removed,
            comments = junk,
            days,
            "回收站与评论垃圾箱自动清理完成"
        );
    }
    Ok((removed, junk))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sweep_always_triggers() {
        assert!(sweep_due(0, 1, SWEEP_INTERVAL_MS));
    }

    #[test]
    fn sweep_respects_interval_boundary() {
        assert!(!sweep_due(
            1_000,
            1_000 + SWEEP_INTERVAL_MS - 1,
            SWEEP_INTERVAL_MS
        ));
        assert!(sweep_due(
            1_000,
            1_000 + SWEEP_INTERVAL_MS,
            SWEEP_INTERVAL_MS
        ));
    }

    #[test]
    fn sweep_ignores_backwards_clock() {
        assert!(!sweep_due(2_000, 1_000, SWEEP_INTERVAL_MS));
    }
}
