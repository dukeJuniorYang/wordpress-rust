# 更新日志

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 与[语义化版本](https://semver.org/lang/zh-CN/)。

## 未发布

### 新增

- 仓库元文件与治理基线：`LICENSE`（源码可见、保留所有权利的专有许可）、`CONTRIBUTING.md` 贡献指南（含贡献者授权条款）、`.github/CODEOWNERS` 代码所有权、`.github/dependabot.yml`（cargo 与 github-actions 每周依赖更新）。
- `deny.toml` 许可证白名单与来源校验：仅放行 OSI/FSF 宽松许可，封禁 GPL/LGPL/AGPL/MPL 强 copyleft 与未知 git 源；`NOTICE.md` 第三方直接依赖署名与许可证归属清单。
- `.gitattributes` 换行符与二进制口径（源码 LF、`*.ps1` CRLF、图像二进制标记）。

### 变更

- 评论豁免历史查询对齐 WP `check_comment()`（#7）：邮箱命中注册用户后按 `user_id` 查已批准评论，未命中按 `author+email` 组合，邮箱为空回退作者名单列；双侧 repo 补 `user_id_by_email` / `has_approved_comment_history`，`CommentWriteRequest` 预留 `user_id` 落库字段（登录态落库随 F8）；新增 `Invoke-CommentExemptionAcceptance.ps1` 真实库回归与三分支 sqlite 单测。
- 后台越权状态码细分（#9）：未登录保持 401 JSON / 303 跳登录，已登录但能力不足改为 403 JSON / 403 提示页；`guard_verdict` 三分支纯函数 + 单测。
- 评论 IP 采集支持可信代理 XFF 解析（#8）：`util::resolve_client_ip` 按 `TRUSTED_PROXIES` 清单从代理链右向左提取首个非可信地址；清单为空或直连不可信时忽略 XFF 防伪造；补 6 项纯函数单测与作者信息回归的伪造 XFF 忽略断言。
- `Cargo.toml` 标记 `publish = false`（专有仓不发布到 crates.io），并补 `description`、`license`、`repository`、`authors` 元数据。
- `.gitignore` 补全环境变量、密钥、崩溃转储、IDE 目录与系统垃圾排项。

### 依赖升级

- 兼容升级：`async-trait` 0.1.95、`bcrypt` 0.19.3、`base64` 0.23.1、`sqlx` 0.9.1、`hmac` 0.13 + `sha2` 0.11；CI 动作用 `actions/checkout` v7。`sqlx` 0.9 收紧动态 SQL 审计，所有拼接表名/条件的 SQL 经 `sqlx::AssertSqlSafe(...)` 显式标注已审计，动态取值仍走 bind 参数；密码哈希向量、单测与真实库登录/上传/后台写回归通过。
- `hmac` 0.13 + `sha2` 0.11（联动 `digest` 0.11）：`new_from_slice` 改由 `KeyInit` trait 提供；HMAC-SHA384 预哈希输出与旧版字节一致。

### 修复

- 无。

### 工程化

- `.github/SECURITY.md` 安全上报策略与披露口径；README 补许可段与版权/商用授权说明。
- 本地门禁入口 `scripts/Invoke-Gate.ps1` 串跑 fmt / deny / clippy / test；`cargo deny check licenses bans sources` 作为许可证与来源校验基线。
- GitHub Actions S1 工作流把 deny 拆为独立门禁步骤，runner 预编译安装 cargo-deny 0.22.3（musl 静态二进制）；Gitee Go 成品草稿对等补 deny 安装与检查步骤。

### 破坏性变更

- 无。

## [0.1.0] - 2026-12-30

### 新增

- 首个可用版本；范围见 README 与 `docs/`。
