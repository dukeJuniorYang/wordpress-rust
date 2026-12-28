//! 领域存储层错误类型，按 HTTP 状态族归类。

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
            RepoError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<sqlx::Error> for RepoError {
    fn from(value: sqlx::Error) -> Self {
        RepoError::Internal(value.into())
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
