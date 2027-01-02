//! wordpress-rust 复刻核心库。
//!
//! 模块从原 binary crate 抽出，供 `src/main.rs` 装配 HTTP 服务，也供 `tests/` 集成测试直接引用。

pub mod auth;
pub mod config;
pub mod date_fmt;
pub mod error;
pub mod logging;
pub mod mail;
pub mod media;
pub mod migrations;
pub mod models;
pub mod password_hash;
pub mod post_format;
pub mod publish_tick;
pub mod ratelimit;
pub mod repo;
pub mod request_trace;
pub mod seed;
pub mod site_time;
pub mod state;
pub mod trash_sweep;
pub mod util;
