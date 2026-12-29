//! 请求级 trace 关联：为每个请求生成短 trace id，贯穿日志 span、请求扩展与响应头。
//!
//! 口径：单进程内由原子序列与时间戳混合生成 16 位十六进制 id，不引入外部 uuid 依赖；
//! trace id 写入请求扩展与 `X-Trace-Id` 响应头，请求 span 携带 method / uri / trace_id，
//! 便于排查时把同一请求产生的全部日志串联起来。不改动既有业务口径与响应文案。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::{extract::Request, http::HeaderValue, middleware::Next, response::Response};
use tracing::{debug, info_span};

/// 响应头名：回写当前请求的 trace id，便于前后端对账。
pub const TRACE_HEADER: &str = "x-trace-id";

static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// 与请求绑定的 trace 标识，放入请求扩展，供后续处理器读取。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceId(pub String);

impl TraceId {
    /// 取 trace id 字符串引用。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 生成当前进程内唯一的 trace id（16 位十六进制小写）。
pub fn new_trace_id() -> String {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    compose_trace_id(seq, time)
}

/// 由序列与时间戳混合出 16 位十六进制 id（纯函数，便于单测确定性断言）。
fn compose_trace_id(seq: u64, time: u64) -> String {
    let value =
        seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ time.wrapping_shl(7) ^ time.wrapping_shr(13);
    format!("{value:016x}")
}

/// 请求上下文中间件：生成 trace id、开启关联 span、回写响应头并记录耗时。
pub async fn request_context(mut req: Request, next: Next) -> Response {
    let tid = new_trace_id();
    let method = req.method().clone();
    let uri = req.uri().path().to_owned();

    let span = info_span!(
        "request",
        trace_id = %tid,
        method = %method,
        uri = %uri,
    );
    let _enter = span.enter();

    req.extensions_mut().insert(TraceId(tid.clone()));

    let start = Instant::now();
    let mut res = next.run(req).await;
    let elapsed = start.elapsed();

    if let Ok(value) = HeaderValue::from_str(&tid) {
        res.headers_mut().insert(TRACE_HEADER, value);
    }

    debug!(
        status = res.status().as_u16(),
        elapsed_ms = elapsed.as_millis() as u64,
        trace_id = %tid,
        "request completed"
    );

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_hex16(value: &str) -> bool {
        value.len() == 16
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn compose_is_lowercase_hex16() {
        let id = compose_trace_id(7, 1_700_000_000);
        assert!(is_hex16(&id), "id 应为 16 位小写十六进制：{id}");
    }

    #[test]
    fn compose_is_deterministic_for_same_input() {
        assert_eq!(
            compose_trace_id(7, 1_700_000_000),
            compose_trace_id(7, 1_700_000_000)
        );
    }

    #[test]
    fn compose_differs_when_sequence_changes() {
        assert_ne!(
            compose_trace_id(1, 1_700_000_000),
            compose_trace_id(2, 1_700_000_000)
        );
    }

    #[test]
    fn new_trace_id_is_valid_and_unique_within_process() {
        let first = new_trace_id();
        let second = new_trace_id();
        assert!(is_hex16(&first));
        assert!(is_hex16(&second));
        assert_ne!(first, second);
    }

    #[test]
    fn trace_id_keeps_inner_string() {
        let trace = TraceId(new_trace_id());
        assert_eq!(trace.as_str().len(), 16);
    }
}
