# NOTICE

本仓库（wordpress-rust）为源码可见、保留所有权利的专有软件，版权方 dukeJuniorYang，详见根目录 [`LICENSE`](LICENSE)。

## 第三方直接依赖

本产品构建时直接依赖以下 Rust crate（版本以 `Cargo.lock` 为准）。许可证均为 OSI/FSF 认可的宽松许可（MIT / Apache-2.0 双许可或单一 MIT），不含 GPL / LGPL / AGPL / MPL 等强 copyleft 依赖。

| Crate | 锁定版本 | 许可证 | 上游 |
| --- | --- | --- | --- |
| axum | 0.8.9 | MIT | https://crates.io/crates/axum |
| serde | 1.0.230 | MIT OR Apache-2.0 | https://crates.io/crates/serde |
| serde_json | 1.0.157 | MIT OR Apache-2.0 | https://crates.io/crates/serde_json |
| tokio | 1.55.0 | MIT | https://crates.io/crates/tokio |
| anyhow | 1.0.105 | MIT OR Apache-2.0 | https://crates.io/crates/anyhow |
| thiserror | 2.0.24 | MIT OR Apache-2.0 | https://crates.io/crates/thiserror |
| sqlx | 0.8.6 | MIT OR Apache-2.0 | https://crates.io/crates/sqlx |
| async-trait | 0.1.92 | MIT OR Apache-2.0 | https://crates.io/crates/async-trait |
| chrono | 0.4.46 | MIT OR Apache-2.0 | https://crates.io/crates/chrono |
| md5 | 0.8.1 | Apache-2.0 OR MIT | https://crates.io/crates/md5 |
| bcrypt | 0.17.1 | MIT | https://crates.io/crates/bcrypt |
| hmac | 0.12.1 | MIT OR Apache-2.0 | https://crates.io/crates/hmac |
| sha2 | 0.10.9 | MIT OR Apache-2.0 | https://crates.io/crates/sha2 |
| base64 | 0.22.1 | MIT OR Apache-2.0 | https://crates.io/crates/base64 |
| image | 0.25.10 | MIT OR Apache-2.0 | https://crates.io/crates/image |
| tracing | 0.1.45 | MIT | https://crates.io/crates/tracing |
| tracing-subscriber | 0.3.24 | MIT | https://crates.io/crates/tracing-subscriber |

## 传递依赖

上表 crate 的传递依赖完整清单以 `Cargo.lock` 为准；许可证分布可用 `cargo deny list` 复核，许可证白名单与来源限制见根目录 [`deny.toml`](deny.toml)。

## 许可证正文

- MIT License 与 Apache License 2.0 全文见各 crate 上游仓库及 crates.io 包页；如需离线存档可在发布前补充对应许可证文本。
