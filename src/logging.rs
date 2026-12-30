//! 日志与崩溃记录落盘（F12）。
//!
//! 口径：
//! - 结构化日志同时输出到 stderr 与日志目录下的 `app.log`（追加写）；级别由 `RUST_LOG` 控制，缺省 INFO，
//!   与既有 stderr 口径一致。文件侧关闭 ANSI 转义，便于离线检索。
//! - panic 钩子把崩溃 payload、线程名、位置与时间戳追加到 `crash.log`；记录写入后再执行原钩子，
//!   不吞掉默认 panic 行为。崩溃记录只写代码位置与 panic 信息，不新增口令 / 哈希 / 凭据采集。
//! - 日志目录由 `WP_LOG_DIR` 配置，默认 `logs/`；目录不可写时退回仅 stderr，不阻断启动。
//! - 本模块只做可观测性落盘，不落盘会话状态；会话内存态边界见 docs/09 R6。

use std::fs::{OpenOptions, create_dir_all};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::Registry;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::layer;
use tracing_subscriber::prelude::*;

use crate::config::AppConfig;

const APP_LOG_FILE: &str = "app.log";
const CRASH_LOG_FILE: &str = "crash.log";

/// 初始化日志订阅与崩溃记录钩子。
///
/// 重复调用以最后一次为准；测试环境一般不调用本函数，直接测纯函数与落盘辅助。
pub fn init(config: &AppConfig) {
    let filter = EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| EnvFilter::new("info"));

    let stderr_layer = layer().with_target(false).with_writer(io::stderr);
    let registry = Registry::default().with(filter).with(stderr_layer);

    match open_append_file(&config.log_dir, APP_LOG_FILE) {
        Ok(file) => {
            let file_layer = layer()
                .with_ansi(false)
                .with_target(false)
                .with_writer(Mutex::new(file));
            registry.with(file_layer).init();
        }
        Err(_) => registry.init(),
    }

    install_panic_hook(config.log_dir.clone());
}

/// 组装单行崩溃记录文本（纯函数，便于单测确定性断言）。
pub fn format_crash_record(timestamp: &str, thread: &str, location: &str, payload: &str) -> String {
    format!("[{timestamp}] PANIC thread={thread} location={location}\npayload={payload}\n")
}

/// 向崩溃日志追加一条记录；目录或文件不可写时返回错误，由调用方决定是否阻断。
pub fn append_crash_record(log_dir: &Path, record: &str) -> io::Result<()> {
    append_text(log_dir, CRASH_LOG_FILE, record)
}

fn open_append_file(dir: &Path, name: &str) -> io::Result<std::fs::File> {
    create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
}

fn append_text(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    let mut file = open_append_file(dir, name)?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

fn install_panic_hook(log_dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = panic_payload_str(info);
        let location = info
            .location()
            .map(|loc| format!("{}:{}", loc.file(), loc.line()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current().name().unwrap_or("main").to_string();
        let timestamp = chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let record = format_crash_record(&timestamp, &thread, &location, &payload);
        let _ = append_crash_record(&log_dir, &record);
        previous(info);
    }));
}

fn panic_payload_str(info: &std::panic::PanicHookInfo) -> String {
    let payload = info.payload();
    if let Some(value) = payload.downcast_ref::<&str>() {
        (*value).to_string()
    } else if let Some(value) = payload.downcast_ref::<String>() {
        value.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_record_keeps_thread_location_and_payload() {
        let record = format_crash_record(
            "2026-12-30 01:02:03.456",
            "worker-1",
            "src/main.rs:88",
            "boom",
        );
        assert!(record.contains("2026-12-30 01:02:03.456"));
        assert!(record.contains("thread=worker-1"));
        assert!(record.contains("location=src/main.rs:88"));
        assert!(record.contains("payload=boom"));
    }

    #[test]
    fn append_crash_record_writes_to_temp_dir() {
        let tmp = std::env::temp_dir().join(format!("wp-rust-crash-{}", std::process::id()));
        let record = format_crash_record(
            "2026-12-30 01:02:03.456",
            "main",
            "src/main.rs:1",
            "test panic",
        );
        append_crash_record(&tmp, &record).expect("追加崩溃记录失败");

        let content = std::fs::read_to_string(tmp.join(CRASH_LOG_FILE)).expect("回读崩溃日志失败");
        assert!(content.contains("payload=test panic"));
        assert!(content.contains("location=src/main.rs:1"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn second_append_keeps_previous_record() {
        let tmp = std::env::temp_dir().join(format!("wp-rust-crash-append-{}", std::process::id()));
        let first = format_crash_record("ts1", "main", "a.rs:1", "first");
        let second = format_crash_record("ts2", "main", "b.rs:2", "second");
        append_crash_record(&tmp, &first).expect("首条追加失败");
        append_crash_record(&tmp, &second).expect("次条追加失败");

        let content = std::fs::read_to_string(tmp.join(CRASH_LOG_FILE)).expect("回读崩溃日志失败");
        assert!(content.contains("payload=first"));
        assert!(content.contains("payload=second"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
