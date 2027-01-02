//! 最小后台鉴权：登录、内存会话、退出与路由保护中间件。
//!
//! 口径：
//! - 登录名从 `wp_users` 查询，口令按 `wp_users.user_pass` 的 WordPress 哈希格式校验
//!   （phpass / `$wp$` 预哈希 bcrypt / 原生 bcrypt / 旧版 MD5，详见 `password_hash` 模块）；
//!   不再读取环境变量口令。用户不存在时用固定假哈希做一次等价校验，避免按响应耗时枚举登录名。
//! - 会话保存在进程内存，重启即失效；Cookie 使用 `HttpOnly` + `SameSite=Lax`。
//! - 连续失败达阈值后在时间窗内拒绝登录，降低暴力猜测风险。

use std::collections::{HashMap, hash_map::RandomState};
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

use axum::{
    Router,
    extract::{Form, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde_json::json;

use crate::models::{AdminUser, Capabilities, Capability, wp_capability_roles};
use crate::password_hash::{hash_wp_password, password_needs_rehash, verify_wp_password};
use crate::state::AppState;

pub const SESSION_COOKIE: &str = "wp_rust_session";
const SESSION_TTL: Duration = Duration::from_secs(2 * 60 * 60);
/// 勾选「记住我」时的会话与 Cookie 寿命（对齐 WP 默认 14 天）。
const REMEMBER_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// 登录名不存在时用于等时校验的固定 phpass 哈希（口令未知，恒不匹配）。
const DUMMY_PASSWORD_HASH: &str = "$P$BL3.D7YbVkiv1TpUhQyyXtDGn.25O.0";

struct AdminSession {
    user: AdminUser,
    expires_at: Instant,
    /// 会话级 CSRF 令牌（对齐 WP nonce 的「随会话签发、不随请求变化」口径）。
    nonce: String,
}

#[derive(Default)]
struct Throttle {
    failures: u32,
    window_start: Option<Instant>,
}

#[derive(Default)]
struct AuthInner {
    sessions: HashMap<String, AdminSession>,
    throttle: Throttle,
}

pub struct AdminAuth {
    inner: Mutex<AuthInner>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    Locked,
    Invalid,
}

impl LoginError {
    fn message(&self) -> &'static str {
        match self {
            LoginError::Locked => "登录失败次数过多，请稍后再试",
            LoginError::Invalid => "登录名或密码错误",
        }
    }

    /// 对应 HTTP 状态码：时间窗内锁定 → 429，凭据无效 → 401。
    ///
    /// 鉴权域轻量枚举，不嵌套根因；文案与状态码均为静态口径，对外响应文案保持不变。
    fn status_code(&self) -> StatusCode {
        match self {
            LoginError::Locked => StatusCode::TOO_MANY_REQUESTS,
            LoginError::Invalid => StatusCode::UNAUTHORIZED,
        }
    }

    /// 稳定机器可读错误标识，仅用于结构化日志与后续 API 扩展；不进入对外响应体。
    fn code(&self) -> &'static str {
        match self {
            LoginError::Locked => "login_locked",
            LoginError::Invalid => "invalid_credential",
        }
    }
}

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 由角色元数据解析会话能力集。
///
/// 缺元键、空值或解析不出角色名时回退管理员（保持现状兼容）；解析出角色集合但不含
/// 管理员角色时挂空能力集。细分能力路由本期不接。
fn capabilities_from_meta(meta: Option<String>) -> Capabilities {
    match meta {
        Some(value) => {
            let roles = wp_capability_roles(&value);
            if roles.is_empty() {
                Capabilities::administrator()
            } else {
                Capabilities::from_role_names(&roles)
            }
        }
        None => Capabilities::administrator(),
    }
}

/// 生成会话令牌。使用带随机种子的 SipHash 混合计数器与单调时钟，输出 32 位十六进制。
fn new_token() -> String {
    let counter = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = Instant::now().elapsed().as_nanos() as u64;
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(counter);
    hasher.write_u64(nanos);
    let high = hasher.finish();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(high);
    hasher.write_u64(counter.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let low = hasher.finish();
    format!("{high:016x}{low:016x}")
}

impl Default for AdminAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminAuth {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(AuthInner::default()),
        }
    }

    fn prune_window(throttle: &mut Throttle, now: Instant) {
        if let Some(start) = throttle.window_start
            && now.duration_since(start) > FAILURE_WINDOW
        {
            throttle.failures = 0;
            throttle.window_start = None;
        }
    }

    /// 登录尝试前调用：时间窗内失败次数达阈值则拒绝。
    pub fn check_throttle(&self) -> Result<(), LoginError> {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        Self::prune_window(&mut inner.throttle, now);
        if inner.throttle.failures >= MAX_FAILURES {
            return Err(LoginError::Locked);
        }
        Ok(())
    }

    /// 记录一次口令校验失败。
    pub fn record_failure(&self) {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        let throttle = &mut inner.throttle;
        Self::prune_window(throttle, now);
        if throttle.window_start.is_none() {
            throttle.window_start = Some(now);
        }
        throttle.failures = throttle.failures.saturating_add(1);
    }

    /// 口令校验成功后清零失败计数。
    pub fn record_success(&self) {
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        inner.throttle.failures = 0;
        inner.throttle.window_start = None;
    }

    /// 为已验证用户创建会话并返回令牌。
    ///
    /// `remember` 为 true 时按「记住我」持久寿命（14 天），否则为浏览器会话寿命（2 小时）。
    pub fn login(&self, user: AdminUser, remember: bool) -> String {
        let ttl = if remember { REMEMBER_TTL } else { SESSION_TTL };
        let token = new_token();
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        inner.sessions.retain(|_, session| session.expires_at > now);
        inner.sessions.insert(
            token.clone(),
            AdminSession {
                user,
                expires_at: now + ttl,
                nonce: new_token(),
            },
        );
        token
    }

    /// 按令牌取当前登录用户；过期会话会被清理并视为未登录。
    pub fn current(&self, token: &str) -> Option<AdminUser> {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        inner.sessions.retain(|_, session| session.expires_at > now);
        inner
            .sessions
            .get(token)
            .map(|session| session.user.clone())
    }

    /// 从请求头解析当前会话用户（读 Cookie 里的会话令牌）；未登录或会话过期返回 `None`。
    ///
    /// 前台路由用它做「按访问者身份放宽可见性」的判定（如私密文章详情），
    /// 与后台中间件 `gate` 的区别是这里不放行也不拒绝，只提供身份。
    pub fn session_user(&self, headers: &axum::http::HeaderMap) -> Option<AdminUser> {
        let token = bearer_token(headers)?;
        self.current(&token)
    }

    pub fn logout(&self, token: &str) {
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        inner.sessions.remove(token);
    }

    /// 取当前会话的 CSRF 令牌；未登录或会话过期返回 `None`。
    ///
    /// 与 `session_user` 一样只读身份信息，不做放行 / 拒绝决定；
    /// 校验由后台 `csrf_guard` 中间件负责，未登录请求交给能力门禁返回 401 / 303。
    pub fn session_nonce(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        let token = bearer_token(headers)?;
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("auth mutex poisoned");
        inner.sessions.retain(|_, session| session.expires_at > now);
        inner
            .sessions
            .get(&token)
            .map(|session| session.nonce.clone())
    }
}

pub fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header_value| header_value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

fn session_cookie(token: &str, max_age: Option<i64>) -> Option<HeaderValue> {
    let age = max_age
        .map(|age| format!("; Max-Age={age}"))
        .unwrap_or_default();
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/{age}"
    ))
    .ok()
}

/// 从请求头中读取当前有效的会话令牌。
fn bearer_token(headers: &axum::http::HeaderMap) -> Option<String> {
    let token = cookie_value(headers, SESSION_COOKIE)?;
    // 同步校验由调用方完成；这里仅确保非空。
    (!token.is_empty()).then_some(token)
}

/// 后台保护中间件：仅要求具备后台入口能力（`AccessAdmin`），未登录 / 能力不足统一拦截。
pub async fn require_admin(State(state): State<AppState>, req: Request, next: Next) -> Response {
    require_gated(State(state), Capability::AccessAdmin, req, next).await
}

/// 按细分能力放行的后台保护中间件：会话有效且持有指定能力才继续。
///
/// 由路由组闭包捕获 `required` 后调用；未登录返回 401 JSON（API）或跳转登录页（页面），
/// 已登录但能力不足返回 403 JSON（API）或 403 提示页（页面），口径见 Q8 / #9。
pub async fn gate(state: AppState, required: Capability, req: Request, next: Next) -> Response {
    require_gated(State(state), required, req, next).await
}

/// 鉴权判定结果：放行 / 未登录 / 已登录但能力不足。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardVerdict {
    Allow,
    Unauthenticated,
    Forbidden,
}

/// 纯判定：按会话用户与所需能力分流，便于单测覆盖三分支。
fn guard_verdict(user: Option<&AdminUser>, required: Capability) -> GuardVerdict {
    match user {
        None => GuardVerdict::Unauthenticated,
        Some(user) if user.capabilities.has(required) => GuardVerdict::Allow,
        Some(_) => GuardVerdict::Forbidden,
    }
}

async fn require_gated(
    State(state): State<AppState>,
    required: Capability,
    req: Request,
    next: Next,
) -> Response {
    let token = bearer_token(req.headers());
    let user = token.as_deref().and_then(|token| state.auth.current(token));

    match guard_verdict(user.as_ref(), required) {
        GuardVerdict::Allow => {
            let mut req = req;
            req.extensions_mut()
                .insert(user.expect("放行分支必然存在会话用户"));
            next.run(req).await
        }
        GuardVerdict::Unauthenticated => unauthorized_response(&req),
        GuardVerdict::Forbidden => forbidden_response(&req),
    }
}

/// 未登录响应口径：后台 API 返回 401 JSON，其余页面跳登录页。
fn unauthorized_response(req: &Request) -> Response {
    if req.uri().path().starts_with("/admin/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "需要登录后台" })),
        )
            .into_response();
    }
    Redirect::to("/admin/login").into_response()
}

/// 已登录但能力不足响应口径：后台 API 返回 403 JSON，其余页面返回 403 提示页（不跳登录）。
fn forbidden_response(req: &Request) -> Response {
    if req.uri().path().starts_with("/admin/api/") {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "error": "无操作权限" })),
        )
            .into_response();
    }
    (StatusCode::FORBIDDEN, Html(render_forbidden_page())).into_response()
}

fn render_forbidden_page() -> &'static str {
    r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>无权限</title>
<style>body{max-width:360px;margin:64px auto;padding:0 16px;font-family:system-ui,sans-serif}.box{text-align:center}a{color:#06c}</style>
<body>
<div class="box">
<h1>403 无权限</h1>
<p>当前账号没有访问该后台页面的权限。</p>
<p><a href="/admin/posts">返回后台首页</a> · <a href="/">返回前台</a></p>
</div>
</body></html>"#
}

pub fn admin_public_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/admin/login",
            get(admin_login_page).post(admin_login_submit),
        )
        .route("/admin/logout", get(admin_logout).post(admin_logout))
}

fn render_login_page(error: Option<&str>) -> String {
    let error_html = match error {
        Some(message) => format!("<p class=\"error\" style=\"color:#b00\">{message}</p>"),
        None => String::new(),
    };
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>登录后台</title>
<style>body{{max-width:360px;margin:64px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0 4px}}input{{width:100%;box-sizing:border-box}}button{{margin-top:16px;width:100%}}.error{{margin:8px 0}}</style>
<body>
<h1>登录后台</h1>
{error_html}
<form method="post" action="/admin/login">
<label for="username">登录名</label><input id="username" name="username" autocomplete="username" required>
<label for="password">密码</label><input id="password" name="password" type="password" autocomplete="current-password" required>
<label style="display:flex;align-items:center;gap:8px"><input id="remember" name="remember_me" type="checkbox" value="1" style="width:auto">记住我</label>
<button type="submit">登录</button>
</form>
<p><a href="/">返回前台</a></p>
</body></html>"#,
    )
}

pub async fn admin_login_page(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(token) = bearer_token(&headers)
        && state.auth.current(&token).is_some()
    {
        return Redirect::to("/admin/posts").into_response();
    }
    Html(render_login_page(None)).into_response()
}

pub async fn admin_login_submit(
    State(state): State<AppState>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Err(err) = state.auth.check_throttle() {
        warn!(code = err.code(), error = ?err, "admin login rejected: throttled");
        return (
            err.status_code(),
            Html(render_login_page(Some(err.message()))),
        )
            .into_response();
    }

    let username = form
        .get("username")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let password = form.get("password").cloned().unwrap_or_default();
    let remember = matches!(
        form.get("remember_me").map(|value| value.as_str()),
        Some("1" | "on" | "true" | "yes")
    );

    let credential = match state.repo.admin_credentials_by_login(&username).await {
        Ok(found) => found,
        Err(err) => {
            error!(error = %err, "admin login lookup failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_login_page(Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };

    let matched = match credential.as_ref() {
        Some(cred) => verify_wp_password(&password, &cred.user_pass),
        None => {
            // 登录名不存在时也执行一次等价开销的哈希校验，避免按耗时枚举账号。
            let _ = verify_wp_password(&password, DUMMY_PASSWORD_HASH);
            false
        }
    };

    let Some(mut credential) = credential.filter(|_| matched) else {
        state.auth.record_failure();
        warn!(
            code = LoginError::Invalid.code(),
            "admin login rejected: invalid credential"
        );
        return (
            LoginError::Invalid.status_code(),
            Html(render_login_page(Some(LoginError::Invalid.message()))),
        )
            .into_response();
    };

    let capabilities = match state.repo.user_capabilities_meta(credential.id).await {
        Ok(meta) => capabilities_from_meta(meta),
        Err(err) => {
            error!(error = %err, "admin login role lookup failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_login_page(Some("服务器读取数据失败"))),
            )
                .into_response();
        }
    };

    // 对齐 WP 6.8+：登录成功后若旧哈希需要升级，重算为当前默认 $wp$2y$12$ 并回写；
    // 回写失败只记录日志，不阻断本次登录。
    if password_needs_rehash(&credential.user_pass) {
        match hash_wp_password(&password) {
            Some(new_hash) => {
                match state
                    .repo
                    .update_user_password_hash(credential.id, &new_hash)
                    .await
                {
                    Ok(()) => credential.user_pass = new_hash,
                    Err(err) => warn!(error = %err, "admin password rehash failed"),
                }
            }
            None => debug!("admin password rehash skipped: password exceeds supported length"),
        }
    }

    state.auth.record_success();
    let token = state.auth.login(
        credential.into_user_with_capabilities(capabilities),
        remember,
    );
    // 勾选记住我下发持久 Max-Age；未勾选为浏览器会话 Cookie（省略 Max-Age，浏览器关闭即清除）。
    let cookie_age = if remember {
        Some(REMEMBER_TTL.as_secs() as i64)
    } else {
        None
    };
    let mut response = Redirect::to("/admin/posts").into_response();
    if let Some(cookie) = session_cookie(&token, cookie_age) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

pub async fn admin_logout(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(token) = bearer_token(&headers) {
        state.auth.logout(&token);
    }
    let mut response = Redirect::to("/admin/login").into_response();
    if let Some(cookie) = session_cookie("", Some(0)) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Capabilities;

    fn user() -> AdminUser {
        AdminUser {
            id: 1,
            user_login: "admin".to_string(),
            display_name: "站点管理员".to_string(),
            capabilities: Capabilities::administrator(),
        }
    }

    #[test]
    fn throttle_locks_after_repeated_failures_and_resets_on_success() {
        let auth = AdminAuth::new();
        assert_eq!(auth.check_throttle(), Ok(()));

        auth.record_failure();
        auth.record_failure();
        auth.record_success();
        assert_eq!(auth.check_throttle(), Ok(()), "成功后失败计数清零");

        for _ in 0..MAX_FAILURES {
            auth.record_failure();
        }
        assert_eq!(
            auth.check_throttle(),
            Err(LoginError::Locked),
            "连续失败达到阈值后锁定"
        );

        auth.record_success();
        assert_eq!(auth.check_throttle(), Ok(()), "成功登录解除锁定");
    }

    #[test]
    fn throttle_window_expires() {
        let auth = AdminAuth::new();
        for _ in 0..MAX_FAILURES {
            auth.record_failure();
        }
        {
            let mut inner = auth.inner.lock().expect("auth mutex poisoned");
            inner.throttle.window_start =
                Some(Instant::now() - FAILURE_WINDOW - Duration::from_secs(1));
        }
        assert_eq!(auth.check_throttle(), Ok(()), "失败窗口过期后恢复可登录");
    }

    #[test]
    fn session_lifecycle_login_current_logout() {
        let auth = AdminAuth::new();
        assert!(auth.current("missing").is_none());

        let token = auth.login(user(), false);
        let current = auth.current(&token).expect("登录后应可读取会话");
        assert_eq!(current.user_login, "admin");
        assert_eq!(current.display_name, "站点管理员");

        auth.logout(&token);
        assert!(auth.current(&token).is_none(), "退出后会话失效");
    }

    #[test]
    fn remember_me_lengthens_session_ttl() {
        let auth = AdminAuth::new();
        let transient = auth.login(user(), false);
        let remembered = auth.login(user(), true);

        let inner = auth.inner.lock().expect("auth mutex poisoned");
        let transient_exp = inner.sessions.get(&transient).expect("会话存在").expires_at;
        let remembered_exp = inner
            .sessions
            .get(&remembered)
            .expect("会话存在")
            .expires_at;
        assert!(
            remembered_exp.duration_since(transient_exp) > Duration::from_secs(12 * 24 * 60 * 60),
            "记住我会话应显著长于浏览器会话"
        );
    }

    #[test]
    fn session_cookie_omits_max_age_for_transient_login() {
        let persistent =
            session_cookie("tok", Some(REMEMBER_TTL.as_secs() as i64)).expect("Cookie 构造成功");
        assert!(persistent.to_str().unwrap().contains("Max-Age=1209600"));

        let transient = session_cookie("tok", None).expect("Cookie 构造成功");
        assert!(!transient.to_str().unwrap().contains("Max-Age="));
    }

    #[test]
    fn expired_session_is_dropped() {
        let auth = AdminAuth::new();
        {
            let mut inner = auth.inner.lock().expect("auth mutex poisoned");
            inner.sessions.insert(
                "stale".to_string(),
                AdminSession {
                    user: user(),
                    expires_at: Instant::now() - Duration::from_secs(1),
                    nonce: "stale-nonce".to_string(),
                },
            );
        }
        assert!(auth.current("stale").is_none());
    }

    #[test]
    fn tokens_are_unique_and_long_enough() {
        let a = new_token();
        let b = new_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn guard_verdict_splits_anonymous_forbidden_allow() {
        let admin = user();
        let guest = AdminUser {
            id: 2,
            user_login: "guest".to_string(),
            display_name: "访客".to_string(),
            capabilities: Capabilities::empty(),
        };
        assert_eq!(
            guard_verdict(None, Capability::ManageSettings),
            GuardVerdict::Unauthenticated
        );
        assert_eq!(
            guard_verdict(Some(&admin), Capability::ManageSettings),
            GuardVerdict::Allow
        );
        assert_eq!(
            guard_verdict(Some(&guest), Capability::ManageSettings),
            GuardVerdict::Forbidden
        );
    }

    #[test]
    fn login_error_status_code_and_message_are_stable() {
        assert_eq!(
            LoginError::Locked.status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(LoginError::Locked.message(), "登录失败次数过多，请稍后再试");
        assert_eq!(LoginError::Invalid.status_code(), StatusCode::UNAUTHORIZED);
        assert_eq!(LoginError::Invalid.message(), "登录名或密码错误");
        assert_eq!(LoginError::Locked.code(), "login_locked");
        assert_eq!(LoginError::Invalid.code(), "invalid_credential");
    }

    fn cookie_headers(token: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}"))
                .expect("Cookie 头合法"),
        );
        headers
    }

    #[test]
    fn session_nonce_is_stable_and_dropped_with_session() {
        let auth = AdminAuth::new();
        let token = auth.login(user(), false);
        let headers = cookie_headers(&token);

        let first = auth.session_nonce(&headers).expect("登录后应有 CSRF 令牌");
        let second = auth.session_nonce(&headers).expect("同一会话可重复读取");
        assert_eq!(first, second, "同一会话的 CSRF 令牌应保持稳定");
        assert_eq!(first.len(), 32, "CSRF 令牌长度与会话令牌一致");
        assert_ne!(first, token, "CSRF 令牌不应复用会话令牌");

        auth.logout(&token);
        assert!(auth.session_nonce(&headers).is_none(), "退出后令牌失效");
    }

    #[test]
    fn session_nonce_absent_for_anonymous_request() {
        let auth = AdminAuth::new();
        assert!(
            auth.session_nonce(&axum::http::HeaderMap::new()).is_none(),
            "未带 Cookie 的请求没有 CSRF 令牌"
        );
        assert!(
            auth.session_nonce(&cookie_headers("missing")).is_none(),
            "无效会话令牌没有 CSRF 令牌"
        );
    }

    #[test]
    fn distinct_sessions_get_distinct_nonces() {
        let auth = AdminAuth::new();
        let a = auth.login(user(), false);
        let b = auth.login(user(), false);
        let nonce_a = auth
            .session_nonce(&cookie_headers(&a))
            .expect("会话 A 令牌");
        let nonce_b = auth
            .session_nonce(&cookie_headers(&b))
            .expect("会话 B 令牌");
        assert_ne!(nonce_a, nonce_b, "不同会话的 CSRF 令牌应互相独立");
    }
}
