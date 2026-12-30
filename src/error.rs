//! 领域存储层错误类型，按 HTTP 状态族归类。
//!
//! 错误按域拆分，状态码映射集中在各自域内，避免 handler 散落硬编码：
//! - 存储域 [`RepoError`]（本文件，`thiserror`）：参数非法 400、资源不存在 404、
//!   唯一性 / 状态冲突 409、内部错误 500；
//!   根因消息只写入日志，对外文案由 handler 既有响应函数产出，保持不变。
//! - 鉴权域 `LoginError`（`auth.rs`）：锁定 429、凭据无效 401，轻量枚举无嵌套根因。
//! - 媒体域 `UploadFailure`（`media.rs`）：上传前置校验 400、内部保存失败 500，保留独立结构。
//!
//! 各域枚举附稳定 `code` 标识（仅日志/内部区分用）；对外响应体仍沿用既有通用文案，不暴露错误码字段。

use axum::http::StatusCode;
use thiserror::Error;

/// 仓库层错误。
///
/// 根因消息只写入内部日志，不直接进入对外响应；对外文案由 handler 层的既有响应函数
/// 产出，保持不变。变体只对应状态族，不暴露机器可读的错误码字段。
#[derive(Debug, Error)]
pub enum RepoError {
    /// 请求参数仓库无法接受，对应 400。本期仓库仍按归一化口径静默处理，预留此分支。
    #[error("无效请求：{0}")]
    InvalidInput(String),

    /// 资源不存在，对应 404。现有写路径仍以 `Option` 返回 `None` 判定 404，此分支备用。
    #[error("未找到：{0}")]
    NotFound(String),

    /// 与既有记录发生唯一性 / 状态冲突（如登录名已存在），对应 409。
    #[error("冲突：{0}")]
    Conflict(String),

    /// 存储 / IO / 未知内部错误，对应 500。
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl RepoError {
    /// 对应 HTTP 状态码。
    pub fn status_code(&self) -> StatusCode {
        match self {
            RepoError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            RepoError::NotFound(_) => StatusCode::NOT_FOUND,
            RepoError::Conflict(_) => StatusCode::CONFLICT,
            RepoError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// 稳定机器可读错误标识，仅用于结构化日志与后续 API 扩展；不进入对外响应体。
    ///
    /// 标识与状态族一一对应：`invalid_input` → 400，`not_found` → 404，
    /// `conflict` → 409，`internal` → 500。
    pub fn code(&self) -> &'static str {
        match self {
            RepoError::InvalidInput(_) => "invalid_input",
            RepoError::NotFound(_) => "not_found",
            RepoError::Conflict(_) => "conflict",
            RepoError::Internal(_) => "internal",
        }
    }
}

impl From<sqlx::Error> for RepoError {
    fn from(value: sqlx::Error) -> Self {
        match value {
            // 单行查询未命中是缺失资源，按 404 口径；其余 sqlx 故障才归内部错误。
            sqlx::Error::RowNotFound => RepoError::NotFound("记录不存在".to_string()),
            other => RepoError::Internal(other.into()),
        }
    }
}

impl From<std::io::Error> for RepoError {
    fn from(value: std::io::Error) -> Self {
        RepoError::Internal(value.into())
    }
}

impl From<serde_json::Error> for RepoError {
    fn from(value: serde_json::Error) -> Self {
        RepoError::Internal(value.into())
    }
}

/// 仓库层方法的返回类型别名。
pub type RepoResult<T> = std::result::Result<T, RepoError>;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn status_code_maps_each_variant_to_its_family() {
        let invalid = RepoError::InvalidInput("参数非法".to_string());
        let not_found = RepoError::NotFound("未找到记录".to_string());
        let conflict = RepoError::Conflict("登录名已存在".to_string());
        let internal = RepoError::Internal(anyhow::anyhow!("boom"));

        assert_eq!(invalid.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(not_found.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(conflict.status_code(), StatusCode::CONFLICT);
        assert_eq!(internal.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn code_matches_status_family() {
        assert_eq!(
            RepoError::InvalidInput("参数非法".to_string()).code(),
            "invalid_input"
        );
        assert_eq!(
            RepoError::NotFound("未找到记录".to_string()).code(),
            "not_found"
        );
        assert_eq!(
            RepoError::Conflict("登录名已存在".to_string()).code(),
            "conflict"
        );
        assert_eq!(
            RepoError::Internal(anyhow::anyhow!("boom")).code(),
            "internal"
        );
    }

    #[test]
    fn external_errors_are_wrapped_as_internal() {
        let io_err = RepoError::from(std::io::Error::other("io failed"));
        let json_err = RepoError::from(serde_json::from_str::<serde_json::Value>("{").unwrap_err());

        assert!(matches!(io_err, RepoError::Internal(_)));
        assert!(matches!(json_err, RepoError::Internal(_)));
        assert_eq!(io_err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn sqlx_row_not_found_maps_to_not_found_not_internal() {
        let row_not_found = RepoError::from(sqlx::Error::RowNotFound);

        assert!(matches!(row_not_found, RepoError::NotFound(_)));
        assert_eq!(row_not_found.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(row_not_found.code(), "not_found");
    }
}
