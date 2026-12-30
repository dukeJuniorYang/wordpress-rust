# wordpress-rust

用 Rust / Axum 复刻一个最小 WordPress 7.2 站点。已在本机 Docker MySQL 8.4 真实库上完成前台读取层、后台写层、最小鉴权与媒体上传链路的在线验收；无完整真实库配置时自动回退 SQLite 样例库供本地开发。

> 本项目只复刻最小样本范围的信息结构与行为，不移植 WP 主题样式、不接入第三方插件。

## 仓库镜像

双端公开，代码与文档保持一致（以 GitHub 为准，Gitee 为镜像）：

- GitHub：https://github.com/dukeJuniorYang/wordpress-rust
- Gitee：https://gitee.com/futbyte/wordpress-rust

## 技术栈

- 语言：Rust（edition 2024）
- Web 框架：Axum 0.8（含 multipart）
- 数据库：sqlx 0.8，同时支持 MySQL / MariaDB 与 SQLite（同一 `Repo` trait 双侧实现）
- 其他：serde / serde_json、tokio、anyhow、chrono、bcrypt / hmac / sha2 / base64 / md5（WordPress 口令哈希）、image（图片解码与缩略图）

## 已实现链路

### 前台读取（真实 MySQL 已验收）

- 文章列表、文章详情、独立页面、分类归档、标签归档、作者归档、搜索
- 已批准普通评论读取；open 文章提供姓名+内容最小提交表单，提交后自动通过落库、回读展示并同步评论计数；草稿 / 页面 / 附件 / 修订不混入文章列表；404 处理
- 站点选项全集读取：标题、标语、home/siteurl、每页文章数、固定链接、分类/标签基数、时区与日期时间格式、评论配置、首页方式与页面 ID
- 封面图（`_thumbnail_id`）与附件元数据读取；数据分布统计接口

### 后台写层（真实 MySQL 已验收）

- 文章：后台列表、新建、更新（标题、正文、摘要、slug、状态、类型、评论开关、分类标签关联、特色封面挂接/解绑）；slug 冲突时按 WP 口径追加编号（同类型同名、排除自身，由 `-2` 起递增）；移入回收站（软删除）、回收站内永久删除（清除文章行、元数据与关联分类标签后重算计数）；不存在文章返回 404
- 分类 / 标签：后台列表、新建、复用（同 taxonomy 下名称或 slug 命中复用已有 term）、更新、删除；计数只统计已发布文章并在写入后全量重算
- 站点设置：19 项 option 事务内 upsert，不产生重复行；枚举值归一化

### 鉴权

- 登录名取自 `wp_users`；口令按 WordPress 哈希校验：phpass `$P$`、`$wp$` 预哈希 bcrypt、原生 bcrypt、旧版 MD5
- 登录成功后按 WP 口径自动 rehash 升级为 `$wp$2y$12$` 并回写；已是当前哈希则不改写
- 内存会话（HttpOnly + SameSite=Lax，2 小时过期）；连续失败 5 次锁定 10 分钟
- 未登录：后台页面 303 跳登录页，后台 API 返回 401 JSON；前台路由不受鉴权影响

### 媒体

- 媒体库列表（关键词筛选、分页、归属文章显示）、上传（HTML 表单与 JSON API，可挂归属文章）、附件删除、附件编辑（标题 / 替代文本 / 归属文章）、静态文件访问
- 图片：PNG / JPEG / GIF / WebP，单文件 ≤10 MB，单边像素 ≤12000；按实际内容识别 MIME；按 `YYYY/MM` 存储，同名自动加后缀
- 上传解码读取 EXIF 方向并在内存转正；方向非平凡时原图按转正图重编码写回、清除方向标记，平凡方向保留上传字节；重编码透传 PNG/JPEG/WebP 的 ICC 色彩 profile，GIF 丢弃 profile；EXIF/XMP 其他标签与内嵌缩略图不保留
- 文档：受控扩展名白名单 PDF / TXT / CSV / DOC / DOCX / XLS / XLSX / PPT / PPTX / ZIP，按扩展名映射 MIME；不解码图片、不生成宽高与派生档，宽高记 0、`sizes` 为空，`filesize` 为字节数
- 允许上传类型清单可在站点设置页配置（`allowed_upload_mimes`，扩展名逗号分隔）；留空回退内置默认全集，保存时规范化为小写、去空去重；不在清单内的扩展名前置拒绝
- 图片大于 150px 生成 thumbnail 缩略图；超 300px 生成 medium、超 1024px 生成 large（保持比例 fit、不放大原图）；写 `attachment` 记录与 `_wp_attached_file` / `_wp_attachment_image_alt` / `_wp_attachment_metadata`
- 静态路径拒绝 `..`、绝对路径、盘符与反斜杠等路径穿越

## 暂缓边界（明确未实现）

- 评论：后台评论列表、待审/已审状态过滤、分页导航、批准/驳回操作（联动文章评论计数）、编辑回写作者与内容、永久删除（已审评论同步回退计数）已落地；暂缓嵌套回复、邮件通知、pingback / trackback、密码保护文章校验
- 文章：快速编辑、历史版本、封面挑选媒体库弹窗内嵌、私密 / 定时 / 密码保护文章放行；回收站“恢复”（untrash）
- 分类标签：层级树展示、默认分类删除保护、`term_group` 别名、批量编辑
- 媒体：裁剪、文档缩略图 / 图标预览；多尺寸仅生成 thumbnail/medium/large 三档且不放大原图；附件编辑不改文件本体、尺寸与 slug；删除附件时不清理 uploads 物理文件与文章封面引用
- 用户与权限：新增 / 编辑用户、角色能力矩阵、记住我、找回密码、验证码、Secure Cookie、注册
- 其他：页面层级与 `menu_order` 排序、日期结构 / 自定义固定链接、页面后台编辑、菜单管理、多站点表、第三方插件表

完整口径与逐项验收记录见 `docs/03-行为对照表.md`。

## 目录结构

```text
.
├── Cargo.toml / Cargo.lock
├── data/
│   └── sample-data.json        # SQLite 样例数据源（sample.sqlite 为生成产物，已忽略）
├── docker/
│   ├── docker-compose.yml       # MySQL 8.4 容器（凭据来自 .env，已忽略）
│   └── init/                   # 初始化 SQL 与 README（SQL 已忽略，勿提交样例数据）
├── docs/                        # 数据字典、后台清单、行为对照表、未确定项、任务清单、Docker 方案
├── scripts/                     # 真实库回归脚本（PowerShell）+ 门禁入口 Invoke-Gate.ps1 / 启动脚本 Start-DevServer.ps1
├── tests/                      # 集成测试（从外部 crate 视角调用公开 API）
└── src/
    ├── lib.rs                   # 库出口：模块声明，供 main.rs 装配与 tests/ 引用
    ├── main.rs                  # Axum 路由装配与服务启动
    ├── config.rs                # 环境变量配置与真实库 / SQLite 回退
    ├── models.rs                # 领域模型与请求 / 响应结构
    ├── repo.rs                  # Repo trait 与 SQLite / MySQL 双侧实现
    ├── auth.rs                  # 登录、会话、鉴权中间件
    ├── password_hash.rs         # WordPress 口令哈希校验与生成
    ├── media.rs                 # 媒体上传、缩略图与静态访问
    ├── seed.rs                  # 样例数据结构
    ├── state.rs                 # Axum 全局共享状态
    ├── request_trace.rs         # 请求 trace 关联中间件（trace id / span / 响应头）
    ├── util.rs                  # 跨模块通用小工具
    └── repo/repo_tests.rs       # 仓库层回归测试（单元测试）
```

## 本地运行

### 1. 启动数据库容器

```powershell
docker compose -f docker/docker-compose.yml up -d
```

数据库凭据从 `docker/.env` 读取（该文件已被 `.gitignore` 忽略，不提交）。

### 2. 配置真实库环境变量（缺任一即回退 SQLite）

```powershell
$env:DB_HOST = "127.0.0.1"
$env:DB_NAME = "wordpress_rust"
$env:DB_USER = "wp_rust"
$env:DB_PASSWORD = "<本地数据库密码>"
$env:WP_TABLE_PREFIX = "wp_"
$env:BIND_ADDR = "127.0.0.1:8080"
# 可选：上传目录，默认相对工作目录的 uploads/
$env:WP_UPLOAD_DIR = "<项目根>/uploads"
# 可选：可信反向代理 IP（逗号分隔），默认空=不信任代理、IP 恒取直连地址
$env:TRUSTED_PROXIES = "10.0.0.1,10.0.0.2"
```

也可用完整连接串 `DATABASE_URL` / `MYSQL_URL`（形如 `mysql://<用户>:<密码>@<主机>:3306/<库名>`）。

### 3. 编译并启动

```powershell
cargo build
cargo run
```

启动后访问：

- 文章列表：<http://127.0.0.1:8080/>
- 文章 JSON：<http://127.0.0.1:8080/api/posts>
- 健康检查：<http://127.0.0.1:8080/health>
- 后台登录：<http://127.0.0.1:8080/admin/login>

样例库 `user_pass` 为占位符，默认无法登录；需写入真实 WordPress 导出的哈希后再登录。

## 测试与回归

本地门禁一键入口（默认串跑格式检查、clippy、测试，任一步失败非零退出）：

```powershell
pwsh -File scripts/Invoke-Gate.ps1
```

也可直接分步执行：

```powershell
cargo fmt --check
cargo clippy --all-targets
cargo test
```

仓库层、鉴权哈希、媒体存储、评论新建与计数、后台评论列表状态过滤与分页、评论批准/驳回计数联动、评论编辑回写与永久删除计数联动、回收站/永久删除、slug 唯一性编号、特色封面挂接解绑与编辑页候选挑选、附件删除与关键词筛选、附件归属校验与列表分页、附件编辑回写 / 404 / 非法归属、多尺寸派生档、受控文档旁路落库、文档魔数校验、上传类型清单配置化与规范化，以及路径穿越、敏感字段去敏、SQL 注入向量、LIKE 关键词 `%`/`_` 通配符字面量转义、trace id 十六进制格式与进程内唯一性、schema 版本对齐、崩溃记录格式与落盘追加等安全专项单元测试共 137 项，默认在每用例独立的临时 SQLite 库上运行；`tests/` 为跨模块集成测试（纯函数、模型映射、去敏/转义与后台能力判定断言），不依赖真实库。后台鉴权已落地能力判定接缝：会话用户挂载能力集，中间件按 `AccessAdmin` 校验；并读取 `wp_usermeta` 的 `wp_capabilities` 解析角色映射能力集（非管理员空集，缺表/缺键回退管理员），既有行为与响应文案不变。

日志经 `tracing` 结构化输出到 stderr 与 `logs/app.log`（文件侧关闭 ANSI）：级别可由 `RUST_LOG` 环境变量覆盖，未设置时兜底 INFO；启动横幅为 info，读取/写入失败与内部错误为 error（错误经结构化字段 `error` 携带，不进入响应），限流/口令无效/rehash 失败为 warn，超长口令跳过 rehash 为 debug。panic 钩子把崩溃 payload、线程名、位置与时间戳追加到 `logs/crash.log`，链式保留默认 panic 行为；日志目录由 `WP_LOG_DIR` 配置，默认 `logs/`，目录不可写退回仅 stderr。每个请求经 `request_trace` 中间件生成 16 位 trace id，开启携带 method/uri/trace_id 的 span 并回写 `X-Trace-Id` 响应头，完成时记录状态与耗时（debug）。日志不打印连接串、SQL、口令、哈希或凭据明文。

真实库 HTTP 回归脚本位于 `scripts/`，需先启动数据库容器并带真实库环境变量启动服务（`scripts/Start-DevServer.ps1` 已固化本地基线环境变量并启动）：

- 可选一键串跑全部真实库回归（需服务已起）：`pwsh -File scripts/Invoke-Gate.ps1 -Regression`。
- 本地只读性能基线（不落库、不设阈值，需服务已起）：`pwsh -File scripts/Invoke-PerfBaseline.ps1`，输出只读路径串行延迟分布与并发吞吐；命名不含 `Acceptance`，不被 `-Regression` 串跑。

- `scripts/Invoke-MediaAuthAcceptance.ps1`：未登录拦截、登录会话、媒体上传、列表回读、缩略图、静态访问，验收后自动清理附件与会话基线。
- `scripts/Invoke-BackendWriteAcceptance.ps1`：文章 / 术语 / 设置写链路与 404、计数回退，验收后清理回退基线。
- `scripts/Invoke-CommentAcceptance.ps1`：评论表单可见、提交 303、回读展示、已审落库与计数 +1、closed 403 / 不存在 404 / 空字段 400，验收后清理回退基线。
- `scripts/Invoke-AdminCommentListAcceptance.ps1`：未登录拦截、后台评论列表 API/页面、待审/已审状态过滤计数一致、分页字段与文章标题带出，待审页面不混入已审作者；只读不落库，结束回退凭据。
- `scripts/Invoke-AdminCommentModerationAcceptance.ps1`：批准待审评论转已审且文章计数 +1、驳回已审转回待审且计数 -1、幂等不重复计数、不存在评论 404；脚本内回退评论状态与计数基线，结束回退凭据。
- `scripts/Invoke-AdminCommentEditDeleteAcceptance.ps1`：编辑评论回写作者与内容并回显、永久删除已审评论同步回退文章计数、列表移除、不存在评论 404；脚本内回退被编辑评论的作者/内容与计数基线，结束回退凭据。
- `scripts/Invoke-PostTrashAcceptance.ps1`：新建文章 → 移入回收站 → 永久删除，核验 trash 状态、文章行/元数据/关系清理、后台列表移除，不存在文章 404，验收后清理回退基线。
- `scripts/Invoke-SlugUniqueAcceptance.ps1`：新建两篇同 slug 文章，核验第二篇按 WP 口径追加 `-2` 编号，验收后清理临时文章并回退基线。
- `scripts/Invoke-ThumbnailAcceptance.ps1`：新建文章挂封面到基线附件、解绑、非法附件 ID 400，核验 `_thumbnail_id` 落库与清除，验收后清理并回退基线。
- `scripts/Invoke-CoverPickerAcceptance.ps1`：核验文章编辑页封面预览、图片附件候选挑选网格与移除按钮，新建页候选网格与暂无封面占位；后端挂接/解绑/400 边界由 Thumbnail 脚本覆盖。
- `scripts/Invoke-MediaDeleteAcceptance.ps1`：关键词筛选命中/不命中、上传临时附件后删除，核验列表移除、postmeta 与 posts 行清除、重复删除与不存在 ID 404，验收后清理物理文件并回退基线。
- `scripts/Invoke-MediaParentPagingAcceptance.ps1`：附件归属 `post_parent` 挂载与非法归属 400、媒体列表分页字段（total/page/per_page/total_pages），上传后总数 +1，验收后清理并回退基线。
- `scripts/Invoke-MediaEditAcceptance.ps1`：附件编辑回写标题 / alt / 归属文章，非法归属 400、不存在附件 404、HTML 编辑页回填，验收后清理并回退基线。
- `scripts/Invoke-MediaSizesAcceptance.ps1`：上传 1600×1000 大图，核验 thumbnail/medium/large 三档落库落盘、medium ≤300、large ≤1024 且不放大原图，验收后清理并回退基线。
- `scripts/Invoke-MediaDocumentAcceptance.ps1`：上传受控 TXT 文档，核验 MIME=text/plain、宽高 0、无派生档、metadata sizes 为空、filesize=字节数、静态访问 MIME 正确，不受控扩展名 .exe 返回 400，验收后清理并回退基线。
- `scripts/Invoke-MediaAllowedTypesAcceptance.ps1`：收窄允许类型清单为仅图片后上传 txt 返回 400、图片仍可上传，恢复基线清单后 txt 可上传；核验清单规范化与回退，验收后清理并回退设置与基线。
- `scripts/Invoke-MediaDocumentSignatureAcceptance.ps1`：真实魔数文档（PDF 头、PK 容器、OLE2 复合文档）可落库；扩展名与文件头不符（纯文本伪装 PDF/docx、PK 伪装 doc、OLE2 伪装 zip）返回 400 且不落库，验收后清理并回退基线。
- `scripts/Invoke-LikeEscapeAcceptance.ps1`：关键词中的下划线 `alpha_beta` 与百分号 `50%` 按字面量命中目标附件，不误命中通配诱饵附件，验收后清理临时附件与物理文件并回退基线。
- `scripts/Invoke-AdminGuardAcceptance.ps1`：遍历全部后台页面与 GET API，未登录页面 303 跳 `/admin/login`、API 返回 401；只读不落库、无需清理回退。

## 文档索引

- `docs/01-数据库字典.md`：表结构与字段口径
- `docs/02-后台操作清单.md`：后台操作项与一期范围
- `docs/03-行为对照表.md`：WP ↔ Rust 逐项行为对照与真实库验收记录
- `docs/04-未确定项确认表.md`：未固定的产品 / 数据 / URL / 状态口径
- `docs/05-合并任务清单与执行顺序.md`：任务拆解与推荐执行顺序
- `docs/06-Docker本地数据库方案.md`：本机数据库环境准备与排障口径
- `docs/07-阶段任务清单.md`：按开发流程阶段拆解的缺口、垂直切片与优先级
- `docs/08-架构与依赖.md`：模块分层、外部依赖清单与关键决策 ADR
- `docs/09-非功能需求与风险.md`：非功能约束、风险台账与验收基线
- `docs/10-时序与状态机.md`：核心流程时序与文章/术语/评论状态流转
- `docs/11-提交前自查清单.md`：提交前门禁、边界、安全、测试与文档核对项
- `docs/12-发布与回归清单.md`：发布前回归场景、版本与发布物现状
- `docs/13-对照课程与WP口径差距及修复方案.md`：对照入门课程与 WP 核心源码的已完成 / 缺失 / 偏差清单，及 P0–P2 分期修复方案
- `docs/14-落地任务拆解清单与未决问题.md`：按依赖关系拆分的可执行小任务（T-01…）与已固定口径（Q1–Q14）

## 许可

本仓库为**源码可见、保留所有权利**的专有许可，非开源软件：公开代码仅供检视，未授予使用、修改、再分发或商业利用的权利，详见根目录 [`LICENSE`](LICENSE)。

版权方为 dukeJuniorYang；商业使用、托管服务或嵌入分发须取得版权方书面授权，授权联系方式：futbyte@qq.com。
