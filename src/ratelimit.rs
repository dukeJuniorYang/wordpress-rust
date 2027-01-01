//! 前台表单限流（`docs/17` G-08，决策 Q20 方案①：只保护评论提交、公开注册、找回密码）。
//!
//! 口径为「固定窗口计数」：每个 (桶, 客户端标识) 记录窗口起点与该窗口内已放行次数，
//! 超限时返回剩余秒数供上层给出重试提示。后台登录的失败锁定属另一套逻辑（`auth` 模块），
//! 这里不重复计数，避免登录态被前台表单配额牵连。
//!
//! 状态为进程内内存表：单实例部署足够；多实例或重启即清零，与 WP 的瞬时缓存同口径。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 桶名常量。固定常量避免运行时拼接字符串出现拼写漂移。
pub const BUCKET_COMMENT: &str = "comment";
pub const BUCKET_REGISTER: &str = "register";
pub const BUCKET_FORGOT: &str = "forgot";

/// 内存表超过该条数时顺手清理过期窗口，避免长期运行无界增长。
const CLEANUP_THRESHOLD: usize = 1024;

/// 单个桶的配额：窗口时长与窗口内允许次数；`limit == 0` 表示关闭该桶。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    pub window: Duration,
    pub limit: u32,
}

impl Quota {
    pub const fn new(window_secs: u64, limit: u32) -> Self {
        Self {
            window: Duration::from_secs(window_secs),
            limit,
        }
    }

    /// 解析 `"次数/窗口秒"` 形态（如 `"5/600"`）；非法输入返回 `None`，由调用方回退默认值。
    pub fn parse(spec: &str) -> Option<Self> {
        let (limit, window) = spec.trim().split_once('/')?;
        Some(Self::new(
            window.trim().parse().ok()?,
            limit.trim().parse().ok()?,
        ))
    }

    /// 配额关闭（不限流）。
    pub fn is_disabled(&self) -> bool {
        self.limit == 0
    }
}

/// 限流判定结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// 超限：`retry_after_secs` 为距离窗口结束的剩余秒数（至少 1 秒）。
    Reject {
        retry_after_secs: u64,
    },
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allow)
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Decision::Allow => None,
            Decision::Reject { retry_after_secs } => Some(*retry_after_secs),
        }
    }
}

/// 纯函数：按配额与上一次记账推进状态，返回判定与新状态。
///
/// 窗口内已满则拒绝且不推进计数（拒绝不延长惩罚，与 WP `wp_check_comment_flood()` 的
/// 「按上一条评论时间算间隔」同向）；窗口过期则重开窗口并计 1 次。
pub fn advance(
    quota: Quota,
    now: Instant,
    previous: Option<(Instant, u32)>,
) -> (Decision, Option<(Instant, u32)>) {
    if quota.is_disabled() {
        return (Decision::Allow, previous);
    }
    match previous {
        Some((started, count)) if now.saturating_duration_since(started) < quota.window => {
            if count >= quota.limit {
                let elapsed = now.saturating_duration_since(started);
                let retry = quota.window.saturating_sub(elapsed).as_secs().max(1);
                (
                    Decision::Reject {
                        retry_after_secs: retry,
                    },
                    Some((started, count)),
                )
            } else {
                (Decision::Allow, Some((started, count + 1)))
            }
        }
        _ => (Decision::Allow, Some((now, 1))),
    }
}

/// 限流表：`(桶名, 客户端标识) -> (窗口起点, 窗口内已放行次数)`。
type HitTable = HashMap<(&'static str, String), (Instant, u32)>;

/// 三桶限流器。桶之间、客户端之间互不影响。
pub struct RateLimiter {
    comment: Quota,
    register: Quota,
    forgot: Quota,
    hits: Mutex<HitTable>,
}

impl RateLimiter {
    pub fn new(comment: Quota, register: Quota, forgot: Quota) -> Self {
        Self {
            comment,
            register,
            forgot,
            hits: Mutex::new(HitTable::new()),
        }
    }

    fn quota(&self, bucket: &str) -> Option<Quota> {
        match bucket {
            BUCKET_COMMENT => Some(self.comment),
            BUCKET_REGISTER => Some(self.register),
            BUCKET_FORGOT => Some(self.forgot),
            _ => None,
        }
    }

    fn max_window(&self) -> Duration {
        self.comment
            .window
            .max(self.register.window)
            .max(self.forgot.window)
    }

    /// 检查并记账。未知桶名按放行处理，避免新增调用点因漏配配额被误伤。
    pub fn check(&self, bucket: &'static str, key: &str) -> Decision {
        let Some(quota) = self.quota(bucket) else {
            return Decision::Allow;
        };
        if quota.is_disabled() {
            return Decision::Allow;
        }

        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap_or_else(|err| err.into_inner());
        if hits.len() > CLEANUP_THRESHOLD {
            let horizon = self.max_window();
            hits.retain(|_, (started, _)| now.saturating_duration_since(*started) < horizon);
        }

        let key = (bucket, key.to_string());
        let (decision, next) = advance(quota, now, hits.get(&key).copied());
        match next {
            Some(state) => {
                hits.insert(key, state);
            }
            None => {
                hits.remove(&key);
            }
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_parse_reads_limit_and_window() {
        let quota = Quota::parse("5/600").expect("应能解析");
        assert_eq!(quota.limit, 5);
        assert_eq!(quota.window, Duration::from_secs(600));
        assert!(Quota::parse("5-600").is_none());
        assert!(Quota::parse("abc/600").is_none());
    }

    #[test]
    fn quota_zero_limit_disables_bucket() {
        let quota = Quota::new(600, 0);
        assert!(quota.is_disabled());
        let now = Instant::now();
        let (decision, _) = advance(quota, now, Some((now, 999)));
        assert!(decision.is_allowed());
    }

    #[test]
    fn advance_allows_up_to_limit_then_rejects() {
        let quota = Quota::new(60, 2);
        let now = Instant::now();
        let (first, state) = advance(quota, now, None);
        assert!(first.is_allowed());
        let (second, state) = advance(quota, now, state);
        assert!(second.is_allowed());
        let (third, _) = advance(quota, now, state);
        assert_eq!(third.retry_after_secs(), Some(60));
    }

    #[test]
    fn advance_reopens_window_after_expiry() {
        let quota = Quota::new(60, 1);
        let start = Instant::now();
        let (first, state) = advance(quota, start, None);
        assert!(first.is_allowed());
        let later = start + Duration::from_secs(61);
        let (second, state) = advance(quota, later, state);
        assert!(second.is_allowed());
        let (third, _) = advance(quota, later, state);
        assert!(third.retry_after_secs().is_some());
    }

    #[test]
    fn limiter_separates_buckets_and_keys() {
        let limiter = RateLimiter::new(Quota::new(60, 1), Quota::new(60, 2), Quota::new(60, 3));
        assert!(limiter.check(BUCKET_COMMENT, "1.1.1.1").is_allowed());
        assert!(!limiter.check(BUCKET_COMMENT, "1.1.1.1").is_allowed());
        // 同 IP 的不同桶互不影响。
        assert!(limiter.check(BUCKET_REGISTER, "1.1.1.1").is_allowed());
        // 同桶的不同 IP 互不影响。
        assert!(limiter.check(BUCKET_COMMENT, "2.2.2.2").is_allowed());
        // 未知桶放行。
        assert!(limiter.check("unknown", "1.1.1.1").is_allowed());
    }
}
