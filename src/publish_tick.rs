//! 到点发布 tick：对齐 WP 的请求触发口径。
//!
//! WP 一期不引入常驻调度器（Q14）：`wp-cron` 由请求顺带触发，默认 60 秒节流一次，
//! 到期任务（含 `publish_future_post`）在请求线程内被取出执行。这里按同一口径复刻：
//! 收到请求时先判断距上次 tick 是否已过间隔，过了就把 `future` 到点的文章转 `publish`，
//! 然后继续处理该请求。不另起常驻线程，也不引入后台进程。
//!
//! 失败不影响请求本身：转换报错只记 warn 日志，请求照常放行。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};

use crate::repo::now_datetime_string;
use crate::state::AppState;

/// tick 间隔（毫秒），与 WP `wp-cron` 的 60 秒默认节流一致。
pub const TICK_INTERVAL_MS: u64 = 60_000;

/// 上次 tick 的毫秒时间戳；0 表示本进程尚未跑过。
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);

/// 判断本次请求是否需要触发 tick（纯函数，便于单测确定性断言）。
///
/// 本进程还没跑过（`last_ms == 0`）时必然触发；否则距上次已过 `interval_ms` 才触发。
pub fn tick_due(last_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    last_ms == 0 || now_ms.saturating_sub(last_ms) >= interval_ms
}

/// 当前毫秒时间戳（仅用于节流判定，不参与业务时间比较）。
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 请求级 tick 中间件：节流通过时把到点的 `future` 文章转为 `publish`。
pub async fn publish_future_tick(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let now = now_millis();
    let last = LAST_TICK_MS.load(Ordering::Relaxed);
    if tick_due(last, now, TICK_INTERVAL_MS)
        && LAST_TICK_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        match state
            .repo
            .publish_due_future_posts(&now_datetime_string())
            .await
        {
            Ok(0) => {}
            Ok(converted) => {
                tracing::info!(converted, "到点发布：future 文章已转为 publish");
            }
            Err(error) => {
                tracing::warn!(error = %error, "到点发布 tick 失败，本次跳过");
            }
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_request_always_triggers() {
        assert!(tick_due(0, 1, TICK_INTERVAL_MS));
    }

    #[test]
    fn respects_interval_boundary() {
        assert!(!tick_due(
            1_000,
            1_000 + TICK_INTERVAL_MS - 1,
            TICK_INTERVAL_MS
        ));
        assert!(tick_due(1_000, 1_000 + TICK_INTERVAL_MS, TICK_INTERVAL_MS));
    }

    #[test]
    fn clock_going_backwards_does_not_trigger() {
        assert!(!tick_due(2_000, 1_000, TICK_INTERVAL_MS));
    }
}
