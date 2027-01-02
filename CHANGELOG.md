# 更新日志

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 与[语义化版本](https://semver.org/lang/zh-CN/)。

## 未发布

### 新增

- 前台分页对齐 WP 路径形态并补齐 `rel` 语义（`docs/17` G-24 闭环）：① `util::page_path(base, page)` 生成 `get_pagenum_link()` 的 `/page/N/` 形态（第 1 页回落基路径），新增 `render_archive_pagination()` 供前台使用（后台 `render_pagination()` 维持 `?page=N`，`/admin/media` 不受影响）；② 前台 prev / next 链接带 `rel="prev"` / `rel="next"`；③ 新增路由 `/page/{n}`（首页 / 搜索）与 `/{base}/{slug}/page/{n}`（分类 / 标签 / 作者 / 年月归档），`page≤1` 归一到基路径；日归档分页 `/2027/01/02/page/2/`（5 段）由固定链接兜底路由识别 `page/N` 后缀后转入同一渲染函数；④ 新增 `paged_query_redirect()`：`?page=N` / `?paged=N` 301 到路径形态（搜索词随行带 `?s=`，日期段先零填充避免二次跳转），`N=1` 不跳；⑤ `ListQuery` 增 `paged` 字段（优先于 `page`）；⑥ 日期归档分页链接改用 `canonical_path()` 作基路径，不再外泄 `/2027/1/page/2/` 这类非规范地址。文章详情页不受影响（WP 的 `<!--nextpage-->` 多页文章仍未实现，跳转只在归档处理器里生效）。新增单测 `page_path_appends_wp_paged_segment`、`archive_pagination_uses_path_form_with_rel_attributes`、`archive_pagination_keeps_search_term_in_query_string`、`paged_query_redirects_to_wp_path_form`；`Invoke-DateArchiveAcceptance.ps1` 增 11 项断言（月归档 `rel=next` 与 `/page/2/` 200、`rel=prev` 回到基路径、旧形态 `?page=2` 301、首页 `/page/2/` 与 `/?page=2` 301、日归档 `/2027/01/02/page/2/` 链接与 200）。
- 通知补全（`docs/17` G-14 闭环）：新增「新用户注册通知管理员」与「评论通过后通知文章作者 + 被回复者」两条链路。注册成功后在 `api_public_register` 组装管理员邮件（收件人 `admin_email`，正文含用户名 / 邮箱 / 后台用户管理链接）；评论通过审核或自动批准时 `notify_comment_authors` 取 repo 新增的 `comment_notify_targets(post_id, comment_id)`（一次查询带回文章作者邮箱、父评论作者邮箱、评论者邮箱与 `comment_parent`）→ `comment_author_recipients()` 去空 / 去重 / 跳过评论者本人 → 按「新评论 / 新回复」两套措辞分别投递。对齐 WP `wp_notify_postauthor()` 与 `wp_new_user_notification( …, 'admin' )`；通知失败只记 warning，不影响注册与审核结果。新增单测 `comment_author_recipients_dedupes_and_skips_commenter`、`comment_author_notify_distinguishes_reply_from_new_comment`、`new_user_notify_carries_login_and_admin_url`、`comment_notify_targets_returns_post_author_parent_and_commenter`。
- 前台页 head 注入 feed 自动发现（`docs/17` §3.4 偏差修复）：`seo_layer` 对每张前台 200 HTML 追加 `<link rel="alternate" type="application/rss+xml" title="{站点名} &raquo; Feed" href="{home}/feed">`，对齐 WP `feed_links()`，阅读器与浏览器扩展可直接发现订阅地址；站点名先转义再拼 `&raquo;` 实体，标题为空时退化为 `Feed`。新增单测 `feed_alternate_link_declares_site_feed`，`Invoke-FeedAcceptance.ps1` 增 4 项断言（首页声明、指向 `/feed`、标题含「站点名 » Feed」、文章页同样声明）。
- 附件删除清理别处封面引用（`docs/17` §3.4 偏差 D-3 修复，对齐 WP `wp_delete_attachment()` 的 `delete_metadata`）：`delete_attachment`（Sqlite / MySQL 双侧）在删附件自身 meta 前先按 `meta_key = '_thumbnail_id' AND meta_value = <附件 ID>` 清掉指向该附件的封面引用，被删附件的 `_thumbnail_id` 不再悬空、文章本身不级联删除；新增单测 `attachment_delete_clears_foreign_thumbnail_reference`（直查 `postmeta` 断言引用 1 → 0 且文章存活），`Invoke-MediaDeleteAcceptance.ps1` 增三段断言（预置引用、删除后清零、文章仍在，无可用文章时输出 SKIP）。
- `/robots.txt` 追加 sitemap 指针（`docs/17` §3.4 偏差 D-2 修复，对齐 `WP_Sitemaps::add_robots()`）：`blog_public=1` 时输出 `User-agent: *` / `Disallow: /admin` / `Sitemap: <home>/sitemap.xml`（host 取 `home` 选项并去尾斜杠），`blog_public=0` 时仍整站 `Disallow: /` 且不给指针；`Invoke-SearchEngineVisibilityAcceptance.ps1` 增三项断言（指针存在、形态正确、所指 sitemap 实际可访问 200）并扩至 22 项。
- 后台评论垃圾箱入口（`docs/17` G-13 / 偏差 D-4 修复，对齐 `wp_trash_comment()` / `wp_untrash_comment()`）：新增 `POST /admin/api/comments/{id}/trash`（任意状态 → `trash`，返回 `status=trashed`）与 `POST /admin/api/comments/{id}/untrash`（`trash` → 待审，返回 `status=pending`），同在 `ManageComments` 能力组并受 nonce 门禁；后台评论列表按当前状态给「移入垃圾箱」或「还原」按钮，`?status=trash` 直接可筛（徽标与过滤子句原本已支持 `trash`，此处补上写入路径）。新增单测 `trash_comment_decrements_count_and_untrash_returns_to_pending`、`comment_list_renders_trash_and_untrash_actions`，`Invoke-AdminCommentModerationAcceptance.ps1` 增 10 项断言（移入回 `trashed`、落库 `trash`、垃圾箱列表可检索、待审 / 已审列表剔除、计数不变、后台垃圾箱页 200 且行内有还原入口、还原回 `pending` 与落库 `0`）。

- 对外可索引能力（`docs/17` G-16，§1.5 C1）：① `seo_layer` 重构为「先取请求路径 → 统一注入」，对前台 200 的 `text/html`（排除 `/admin`、`/api`、`/wp-content`）注入自指 `<link rel="canonical">`，`canonical_href()` 折叠重复斜杠、去尾斜杠（根路径保留 `/`）、丢弃查询串；② `DateArchive::canonical_path()` 输出零填充路径，`date_archive_fallback` 形态不符时 301 到规范地址（`/2027/1/2` → `/2027/01/02`）；③ 新增 `GET /sitemap.xml`（首页 + 最新 2000 篇文章 + 页面 + 分类/标签，`lastmod` 为带站点偏移的 W3C 时间，空值不输出）。
- 回收站与垃圾评论自动清理（G-17，§1.5 C2）：新增 `trash_sweep` 模块，请求级中间件 `sweep_tick` 按 1 小时节流触发（复用 `publish_tick` 口径），`sweep()` 先逐条永久删除超期回收站文章（单条失败记 warn 继续）再清超期垃圾评论；新增配置 `EMPTY_TRASH_DAYS`（默认 30，`0` = 永不清理；该 `0` 语义已在后续条目改为对齐 WP 的「禁用回收站」）。repo 双侧新增 `list_expired_trash_ids` / `delete_expired_spam_comments`（均带 `> '1971-01-01'` 保护，MySQL 侧 `CAST(ID AS SIGNED)` 适配 BIGINT UNSIGNED），并新增手动入口 `POST /admin/api/maintenance/sweep`（`ManageSettings` + nonce，返回 `{days, posts, comments}`），媒体库页带「立即清理」按钮。
- 附件详情页、响应式 `srcset` 与图片旋转（G-18，§1.5 C3）：① 新增 `GET /attachment/{id}`（图片给原图 + `srcset` + `sizes` + 尺寸/大小 + 归属文章链接，非图片只给文件直链，不存在 404）；② `media::srcset_from_metadata` 按 `_wp_attachment_metadata` 的派生档宽度 + 原图宽度升序去重生成候选，少于两个候选或元数据缺失时退回单张 `src`，文章详情页封面 `figure > img` 同步输出 `srcset` / `sizes`；③ 媒体编辑页展示原图尺寸与派生档清单并提供 90° / 180° / 270° 旋转，`POST /admin/media/{id}/rotate` 在内存里完成「解码转正 → 旋转 → 重编码原图与三档派生」后一次性落盘、删除不再需要的旧派生文件，回写元数据（新增 `update_attachment_metadata` 双侧实现），非位图 / 缺元数据 / 非法角度均 400。
- 两条真实库验收脚本：`Invoke-PublicMediaAcceptance.ps1`（canonical / sitemap / 日期归档 301 / 附件页 / srcset / 封面 srcset / 旋转宽高互换与派生重建 / 非法角度）、`Invoke-TrashSweepAcceptance.ps1`（只删超期、当天与已发布保留、只按保留期判 spam、第二轮幂等、`EMPTY_TRASH_DAYS=0` 分支）。
- 后台文章列表筛选与批量操作（`docs/17` G-09 / G-10，§1.4 B1 / B2）：repo 侧新增 `AdminPostFilter` 与 `admin_post_filter_clause`（状态 / 关键词 title+content 带 `ESCAPE '!'` / 作者 / 分类 `EXISTS term_relationships` / 起止日期），`list_admin_posts_filtered` 与 `count_admin_posts_filtered` 双侧同文本实现、列表与计数同口径；后台列表页新增筛选面板（关键词 / 作者 / 分类 / 状态 / 起止日期），翻页与批量回跳都带回筛选串。新增 `POST /admin/api/posts/bulk`（trash / restore / delete / sticky / unsticky，`ids` 逗号分隔，逐条执行并统计 `processed` / `failed`，单条失败不影响其余，`return_to` 只接受 `/admin/posts` 前缀），列表页每行勾选框由脚本收集进 hidden `ids`。
- 后台用户列表分页 / 搜索 / 角色筛选 / 删除与个人资料自助页（G-11 / G-12，§1.4 B3 / B4）：repo 侧新增 `AdminUserFilter` 与 `admin_user_filter_clause`（登录名 / 邮箱 / 显示名三列 LIKE + capabilities 角色匹配）、`list_users_filtered` / `count_users_filtered`，以及单事务 `delete_user(id, reassign_to)`（接收者为空时内容 `post_author` 归 0 保留为无主、清 usermeta 缺表容忍、删用户）；用户页每页 20 条带搜索与角色筛选，每行删除表单带接收者下拉，ID=1 只显示「主管理员」。新增 `/admin/profile`（get + post，只要求登录、不走 `ManageUsers`）：显示名 / 邮箱 / 昵称 / 名 / 姓 / 简介可改，邮箱查重排除自己，改密须校验当前密码且两次一致。
- 两条真实库验收脚本：`Invoke-AdminPostBatchAcceptance.ps1`（45 项，覆盖五项筛选与计数同口径、五种批量动作、混入非法 ID 的失败隔离、未知 action 400，粘性选项与文章数回退基线）、`Invoke-AdminUserManageAcceptance.ps1`（41 项，覆盖用户分页 / 搜索 / 角色筛选、删除并转移内容、删除保留无主、当前登录账号 400、不存在 404、资料页保存 / 邮箱占用 / 空显示名 / 当前密码错误 / 改密后新口令登录）。
- 后台 CSRF nonce 门禁（`docs/17` G-01）：会话级 nonce 随登录签发（32 位十六进制），新增 `csrf_guard` 中间件对带会话的后台写请求校验，令牌取请求头 `X-WP-Nonce` 或表单字段 `_wpnonce`，失败返回 403（`/admin/api` 为 `error=csrf_failed` JSON）；后台页面统一注入脚本自动补 hidden 字段与 fetch 请求头。匿名写请求仍交给能力门禁返回 401 / 303，不被报成 CSRF 失败。
- 前台表单限流（`docs/17` G-08，决策 Q20 方案①）：新增 `ratelimit` 模块（`Quota` 窗口配额、纯函数 `advance`、三桶 `comment` / `register` / `forgot` 的 `RateLimiter`，`limit=0` 关闭、超 1024 条顺手清理过期项）。默认取 WP 口径：评论同 IP 15 秒 1 条（`COMMENT_FLOOD_INTERVAL_SECS`）、注册 5 次 / 600 秒（`REGISTER_RATE_LIMIT`）、找回 3 次 / 600 秒（`FORGOT_RATE_LIMIT`）。超限返回 429 + `Retry-After`（评论与找回为 HTML 提示，注册为 `error=rate_limited` 的 JSON）；客户端 IP 复用 `resolve_client_ip`，`X-Forwarded-For` 仅对可信代理生效。
- 文章 RSS 订阅源（G-15，决策 Q18 最小实现）：新增 `GET /feed` 与 `/feed/`，输出 `application/rss+xml; charset=utf-8` 的 RSS 2.0，最多 10 条；复用列表装配保证条目链接与固定链接结构一致，标题 / 摘要经 XML 转义，`pubDate` 由 `date_gmt` 经 `rfc822_date` 转 RFC 822。评论与分类 feed 未做。
- 两条真实库验收脚本：`Invoke-FormRateLimitAcceptance.ps1`（7 项，用 `curl --interface` 绑定独立回环地址避免污染其它脚本计数，服务关闭限流时自适应输出 SKIP）、`Invoke-FeedAcceptance.ps1`（20 项）。
- 日期归档页（`docs/17` G-04，决策 Q15 方案③「结构优先、仅形态不匹配时日期兜底」）：`util::DateArchive`（年月日三段解析、本地化标题「2027 年 / 2027 年 1 月 / 2027 年 1 月 2 日」、`base_path` 与左闭右闭时间区间，月上界按 `days_in_month` 避免非法日期字面量，含闰年判定）+ `date_archive_from_segments`（4 位年、月 1–12、日 ≤ 当月天数）；repo 双侧新增 `list_posts_by_date_range` / `count_posts_by_date_range`；`main::build_date_archive` 复用 `render_term_list` 的 `term{name,description}` 形状，空归档不渲染（404）。两段 / 三段路径仅在固定链接结构形态不匹配时兜底，一段路径不兜底（`/%postname%/` 下 `/2027/` 与 WP 一致按 slug 处理并 404）。
- 搜索引擎可见性开关生效（G-02）：新增 `GET /robots.txt`（允许收录时仅挡 `/admin`，`blog_public=0` 时整站 `Disallow: /`）与最外层中间件 `seo_layer`（关闭收录时对 `text/html` 注入 `<meta name="robots" content="noindex, nofollow">`，JSON 与 404 不注入）。
- 全站安全响应头（G-07）：`X-Content-Type-Options: nosniff`、`X-Frame-Options: SAMEORIGIN`、`Referrer-Policy: strict-origin-when-cross-origin`，HTML 与 JSON 一致。
- 私密文章可见性（G-03，决策 Q17 方案①）：能力模型新增 `Capability::ReadPrivatePosts`（位 `1 << 7`，仅 administrator 与 editor 持有）；`auth::session_user(headers)` 供前台 handler 取当前访问者；`build_detail_visible` 先 publish 再 private 判定，作者本人或持该能力者渲染，其余 404 不泄露存在性；前台详情、详情接口、术语归档、固定链接四个入口统一接入。
- 三条真实库验收脚本：`Invoke-DateArchiveAcceptance.ps1`（39 项）、`Invoke-SearchEngineVisibilityAcceptance.ps1`（18 项）、`Invoke-PostVisibilityAcceptance.ps1`（19 项），均自清理且可复跑。
- 仓库元文件与治理基线：`LICENSE`（源码可见、保留所有权利的专有许可）、`CONTRIBUTING.md` 贡献指南（含贡献者授权条款）、`.github/CODEOWNERS` 代码所有权、`.github/dependabot.yml`（cargo 与 github-actions 每周依赖更新）。
- `deny.toml` 许可证白名单与来源校验：仅放行 OSI/FSF 宽松许可，封禁 GPL/LGPL/AGPL/MPL 强 copyleft 与未知 git 源；`NOTICE.md` 第三方直接依赖署名与许可证归属清单。
- `.gitattributes` 换行符与二进制口径（源码 LF、`*.ps1` CRLF、图像二进制标记）。

### 变更

- 文章与术语链接带尾斜杠（`docs/17` §3.4 偏差 D-5 修复，对齐 WP `get_permalink()` 的 `/%postname%/`）：`build_post_permalink` 与 `term_url` 输出尾部补 `/`（`?p=ID` 查询串形态不动），canonical / `sitemap.xml` / feed / 站内链接因此统一到同一形态；`canonical_href` 改为按目录型路径补尾斜杠，新增 `directory_style_url()` 排除文件型（末段含 `.`）、日期归档（各段纯数字，与既有的零填充 301 形态保持一致）与无带斜杠路由的 `/attachment`、`/posts`、`/register`、`/forgot-password`、`/reset-password`、`/feed`，避免 canonical 指向 404。无斜杠形态仍直接 200（未加 `redirect_canonical` 式 301 归一化）。单测 `canonical_href_collapses_slashes_and_adds_trailing_slash` 扩到 8 条断言、11 处 permalink 期望与 3 处 `post_url` 期望改为带斜杠形态；`Invoke-PublicMediaAcceptance.ps1` 的文章页 canonical 与 sitemap 文章 URL 两条断言改为带斜杠形态；53 条真实库脚本全 PASS。
- `EMPTY_TRASH_DAYS=0` 语义对齐 WP（`docs/17` §3.4 偏差 D-1 修复）：`0` 由「保留回收站但永不自动清理」改为「禁用回收站」——新增 `recycle_bin_enabled()` 判定与 `trash_or_delete_post()`，`0` 时 `POST /admin/api/posts/{id}/trash` 与批量 `action=trash` 直接走 `delete_post_permanently()`（接口返回 `status=deleted`），不再产生 `trash` 状态；后台列表单篇按钮与批量下拉文案同步改为「永久删除」（确认语说明回收站已禁用）；`trash_sweep` 与 `POST /admin/api/maintenance/sweep` 在 `0` 时返回 `skipped`（无回收站内容可清理）。新增单测 `recycle_bin_disabled_switches_trash_to_permanent_delete`，`Invoke-TrashSweepAcceptance.ps1` 的 `0` 分支增三项断言（移入即删除、posts 行清除、无 trash 状态）。
- 评论状态写入由布尔扩为四态枚举（`docs/17` G-13 / 偏差 D-4）：trait 方法 `set_comment_approved(id, bool)` 替换为 `set_comment_status(id, verdict)`，`CommentVerdict` 新增 `Trash` 变体（`as_db_str()` 为 `trash`，只由后台手动产生，`decide_comment_verdict` 不返回它），`approve` / `unapprove` 与新增的 `trash` / `untrash` 共用同一入口；`comment_count` 联动改为按「当前是否 `1` → 目标是否 `is_approved`」的差值执行（`-1` / `0` / `+1`，仅非零时写库），顺带修掉原实现「`spam` / 垃圾箱 → 待审」会把计数错误 -1 的隐患。
- `delete_expired_spam_comments(days)` 更名 `delete_expired_junk_comments(days)`：清理条件由 `comment_approved = 'spam'` 扩为 `IN ('spam', 'trash')`，垃圾评论与垃圾箱评论同保留期口径、`EMPTY_TRASH_DAYS=0` 时整体跳过（`trash_sweep` 日志与模块说明同步为「回收站与评论垃圾箱」）。此为对 WP 的有意加强：`wp_scheduled_delete()` 只清 `spam` 评论。新增单测 `expired_trash_comment_is_removed_by_junk_cleanup`，`Invoke-TrashSweepAcceptance.ps1` 增「超期垃圾箱评论已被删除」「当天垃圾箱评论保留」两项断言。

- 日期归档的非零填充路径由「按 slug 命中即渲染、不纠正」改为 301 跳到零填充规范形态（`/2027/1/2` → `/2027/01/02`）；状态码取 `301 Moved Permanently`（不走 `Redirect::permanent` 的 308），与 WP `redirect_canonical` 口径一致。
- 固定链接补齐 `%tag%` 生成与 `%post_id%` 解析（G-06）：`build_post_permalink` 增第 8 参 `tag`（空值回退 `tag`）并展开 `%tag%`；`post_url` 重构为 `post_url(options, post, terms, author_nicename)`，内部经 `primary_category_slug` / `primary_tag_slug` 取值；新增 `permalink_post_id_from_segments`（要求结构含 `%post_id%`、位于末段、不与 `%postname%` / `%pagename%` 混排、纯数字且 >0）；`%category%` / `%author%` / `%tag%` 共用非空段校验。
- 搜索总数改为全量口径（G-05）：`build_list` 搜索分支由 `total = posts.len()`（本页条数）改为 `count_search_posts`，`total` / `total_pages` 与翻页链接恢复正确。
- 前台归档与固定链接补带尾斜杠的别名路由（`/category/{slug}/`、`/tag/{slug}/`、`/{base}/{slug}/`、三段至五段路径、`/author/{nicename}/`、`/{slug}/`），与 WordPress 生成链接的实际形态一致。

- 固定链接标签补齐 `%category%` / `%author%`（口径 #34 后续切片）：`build_post_permalink` 增 `category` / `author_nicename` 两参并展开两标签（空值分别回退 WP 默认分类 slug `uncategorized` 与占位 `author`），`Author` 结构与 repo 双侧 `author` / `author_by_nicename` / `authors_by_ids` 补 `user_nicename` 列，主分类取 `terms` 中首个 `category` 项（近似 `get_the_category()[0]`）；`permalink_slug_from_segments` 支持两标签的形态校验（不校验术语 / 作者归属），两段路径 `/{base}/{slug}` 改为「先按结构解析、命中文章即渲染，否则回落分类 / 标签归档」，新增五段路由 `/{a}/{b}/{c}/{d}/{e}` 服务 `/%year%/%monthnum%/%day%/%category%/%postname%/` 一类结构。补单测（两标签展开、空值回退、两标签解析、五段解析、`post_url` 端到端）与 `Invoke-DateDisplayAcceptance.ps1` 13 项真实库断言（分类型 / 作者型 / 五段链接生成与访问、归档回落、五段 404）。`%tag%` 与 `%post_id%` 的访问解析仍未支持，各形态段不做 301 规范化。

- 评论审核判定按 WP `check_comment()` 源码收口（口径 #33 后续切片）：`decide_comment_verdict` 新增 `has_author_and_email` 入参，「曾批准作者豁免」开关（`comment_previously_approved`）正式接入判定——WP 默认开启时无已批准历史的新访客入待审、有关键词命中或手动审核开启时豁免不生效、author 或 email 缺一即待审；修复此前该开关完全不参与判定导致「新访客一律直过」的偏差。补 3 组单测（新访客待审、缺邮箱待审、关键词覆盖豁免），`Invoke-CommentExemptionAcceptance.ps1` 扩至 15 项断言；直过通路脚本显式关闭该开关并在 finally 恢复。

- 评论豁免历史查询对齐 WP `check_comment()`（#7）：邮箱命中注册用户后按 `user_id` 查已批准评论，未命中按 `author+email` 组合，邮箱为空回退作者名单列；双侧 repo 补 `user_id_by_email` / `has_approved_comment_history`，`CommentWriteRequest` 预留 `user_id` 落库字段（登录态落库随 F8）；新增 `Invoke-CommentExemptionAcceptance.ps1` 真实库回归与三分支 sqlite 单测。
- 后台越权状态码细分（#9）：未登录保持 401 JSON / 303 跳登录，已登录但能力不足改为 403 JSON / 403 提示页；`guard_verdict` 三分支纯函数 + 单测。
- 评论 IP 采集支持可信代理 XFF 解析（#8）：`util::resolve_client_ip` 按 `TRUSTED_PROXIES` 清单从代理链右向左提取首个非可信地址；清单为空或直连不可信时忽略 XFF 防伪造；补 6 项纯函数单测与作者信息回归的伪造 XFF 忽略断言。
- `Cargo.toml` 标记 `publish = false`（专有仓不发布到 crates.io），并补 `description`、`license`、`repository`、`authors` 元数据。
- `.gitignore` 补全环境变量、密钥、崩溃转储、IDE 目录与系统垃圾排项。

### 修复

- 单段固定链接结构下的文章链接 404：`/%postname%/` 生成的 `/{slug}` 只命中页面处理器，文章全部 404（首页列表与 RSS 条目链接都受影响）。`page_page` 改为「先按页面解析，未命中且固定链接结构本身接受单段 slug 时回落文章」，回落同样按访问者身份判定私密可见性。
- 未匹配路由的请求被后台兜底吞掉并重定向登录页：`admin_home` 的 `.layer(require_admin)` 把默认 fallback 一并包裹，merge 后全站未匹配请求（如 `/2027/01/`、`/foo/bar/`、`/archive/x/`）在未登录时返回 `303 /admin/login` 而非 404。改为在 `merge(admin_protected)` 之后显式 `.fallback(fallback_not_found)`，返回前台「未找到页面」404。
- 验收脚本读取响应头在 PowerShell 7 下的兼容问题：成功响应的 `Headers` 是字典（只有 `Keys`），异常路径的 `HttpResponseMessage.Headers` 才有 `GetValues`，现按两种对象分别取值。

### 依赖升级

- 兼容升级：`async-trait` 0.1.95、`bcrypt` 0.19.3、`base64` 0.23.1、`sqlx` 0.9.1、`hmac` 0.13 + `sha2` 0.11；CI 动作用 `actions/checkout` v7。`sqlx` 0.9 收紧动态 SQL 审计，所有拼接表名/条件的 SQL 经 `sqlx::AssertSqlSafe(...)` 显式标注已审计，动态取值仍走 bind 参数；密码哈希向量、单测与真实库登录/上传/后台写回归通过。
- `hmac` 0.13 + `sha2` 0.11（联动 `digest` 0.11）：`new_from_slice` 改由 `KeyInit` trait 提供；HMAC-SHA384 预哈希输出与旧版字节一致。

### 修复

- MySQL 8.4 非 TLS 连接启动失败：sqlx 启用 `mysql-rsa` 特性，`caching_sha2_password` 首连可完成 RSA 公钥交换（此前报 `RSA auth backend disabled`）。

### 工程化

- 后台验收脚本统一携带 CSRF 令牌：`RegressionCommon` 新增 `Get-AdminHeaders` / `Get-AdminCsrfNonce` / `Get-ResponseHeader`（按 Cookie 惰性抓一次后台页面取 `var WP_NONCE` 并缓存，取不到降级为只带 Cookie）；33 个脚本的 122 处 `-Headers @{ Cookie = $x }` 改为 `-Headers (Get-AdminHeaders $BaseUrl $x)`，匿名 401 断言保持原样。新增 `Invoke-AdminCsrfAcceptance.ps1`（15 项，写请求打向不存在的文章 ID，无副作用）。
- 回归与 CI 环境的限流开关：各验收脚本从同一 IP 连发评论 / 注册，保留生产配额会让相邻脚本互相限到 429。CI（`ci.yml` 的 S2 启动步骤）与本地全量回归驱动显式设 `COMMENT_FLOOD_INTERVAL_SECS=0`、`REGISTER_RATE_LIMIT=0/600`、`FORGOT_RATE_LIMIT=0/600`；限流本身由 5 个单测与窄配额环境下的 `Invoke-FormRateLimitAcceptance.ps1` 覆盖。


- `.github/SECURITY.md` 安全上报策略与披露口径；README 补许可段与版权/商用授权说明。
- 本地门禁入口 `scripts/Invoke-Gate.ps1` 串跑 fmt / deny / clippy / test；`cargo deny check licenses bans sources` 作为许可证与来源校验基线。
- GitHub Actions S1 工作流把 deny 拆为独立门禁步骤，runner 预编译安装 cargo-deny 0.22.3（musl 静态二进制）；Gitee Go 成品草稿对等补 deny 安装与检查步骤。
- 远程 CI 扩为三阶段（`docs/16` §2）：S1 静态门禁、S2 真实库回归（`mysql:8.4` 服务容器 + 导入 `docker/ci-baseline.sql` + 后台起应用 + 40 条回归脚本 + 日志归档）、S3 release 打包（标签或手动触发，产出 tar.gz + SHA256SUMS，标签时建 Release）。三阶段共用 `.github/actions/prepare` 复合动作（Rust/gcc/pwsh/cargo-deny/cargo 缓存），门禁判断仍只落在 `Invoke-Gate.ps1` 与 `*Acceptance.ps1`。
- 新增受控基线 `docker/ci-baseline.sql`（不含真实哈希，本地导出仍由 `.gitignore` 排除），使 runner 能每轮重建同一套 schema 与样例数据。
- 回归脚本跨平台化：`RegressionCommon.ps1` 补 `TEMP/TMP` 回填、`FixturePassword`/`AdminPassword` ← `WP_TEST_PASSWORD` 映射，新增纯托管 `New-TestPngBytes`/`Save-TestPng`（8bit 真彩 + zlib 存储块 + CRC32）替换 GDI+ 绘图片段，路径拼接改用 `[System.IO.Path]::DirectorySeparatorChar`；`Invoke-PerfBaseline.ps1` 补 dot-source 共享模块。
- master 保护规则升级：必过检查由单一 `static` 扩为 `static` + `S2 regression`（`strict` 保留），并开启 `require_code_owner_reviews`（`.github/CODEOWNERS` 生效）；签名提交因签名密钥未注册（PAT 缺 `admin:ssh_signing_key`）仍暂缓。
- S3 release 首轮实跑验证：以 `workflow_dispatch` 触发 master `8e60e23`（run #63），S1/S2/S3 三 job 全绿，产出 `release-master` artifact（6.74 MB，含 tar.gz 与 `SHA256SUMS.txt`，保留 30 天）与 `regression-backend-logs`；非标签触发不创建 Release，符合设计。
- 提交签名（SSH 方案）：新增专用无口令签名密钥 `~/.ssh/id_ed25519_signing`（与推送用 `id_ed25519` 分离），仓库级配置 `gpg.format=ssh`、`user.signingkey`、`commit/tag.gpgsign=true`、`gpg.ssh.allowedSignersFile`，提交者身份改为账号 noreply 邮箱以避免 Unverified；该公钥已在 GitHub 注册为 Signing Key 并开启 master `required_signatures`，已签名提交经验签 `verified=true / reason=valid`（口径见 `docs/16` §4.3）。
- Gitee Go 侧 S1 流水线落地：定义回写到 `.workflow/wordpress-rust-ci.yml`（非旧例 `.gitee/workflows/`，该旧文件已删除），Gitee master `80bcde0` 生效；自托管主机组 `wordpress-rust-linux`（id `30519`）在云主机注册 runner 并保持 ONLINE、心跳正常。但第 1–11 次构建全部在调度阶段失败（`agents not available`；#11 `11191784` 为提工单约 7 小时后的复跑，6 个 job 同秒全失败）——公共池 `gitee-go`、主机组标识、数字 id 三种取值与单步 `echo` 探针均复现；计费接口返回 `active / beUnLimitTime / 1000 核分` 而旧计费页显示「未开通 Gitee Go 仓库、0 分钟」，已提工单 [#IL7KMM](https://gitee.com/oschina/git-osc/issues/IL7KMM)，实测与待决见 `docs/16` §3.4（含 `gitee pipeline build view --json` 直读 job 级报错的排查口径）。
- Gitee 侧 CI 定位决策（2027-01-01）：**Gitee 只作代码镜像，必过门禁只认 GitHub Actions**。Gitee Go 定义以「待平台恢复后启用」状态留存，master 保护 `contexts` 保持为空；Gitee 侧不使用任何付费功能（不购加时包、不扩容、不升级企业版）。`.workflow/wordpress-rust-ci.yml` 由「仅 Gitee 有」改为两仓一致（GitHub 侧补入带注记版本，文件头写明非生效门禁与恢复顺序），决策、依据与风险见 `docs/16` §3.5。
- 定时发布触发内核（#11）：新增 `src/publish_tick.rs`，按 WP 的请求触发口径（`wp-cron` 每请求顺带触发、60 秒节流）在中介件里调用 `Repo::publish_due_future_posts`，把 `post_type='post'` 且 `post_status='future'`、`post_date <= now` 的行转 `publish`（只改状态、保留原定时时刻、页面不参与，转换失败只记 warn 不影响请求）；sqlite / mysql 双侧实现，MySQL 侧 `CAST(post_date AS CHAR)` 后再比较；`Repo::now_datetime_string` 与文章写入共用同一时钟基线；单测覆盖到期转换、未到期保持、页面不转换、重复触发幂等与节流判定边界。后台「定时」状态与发布日期输入、回归脚本留待下一批（`docs/14` #11）。
- 删除已废弃的 `.gitee/workflows/ci.yml`：`docs/16` 早已按实测改口径到 `.workflow/wordpress-rust-ci.yml` 并写明旧文件已删除，GitHub 侧此前仍保留该文件，属文档与仓库不一致，本次补齐删除。
- 固定链接日期段本地化并接通访问侧：`post_url` 改为先把 `post_date`（UTC）按 `gmt_offset` 换算成本地日期再展开 `%year%/%monthnum%/%day%`，跨日不再出现「链接日期比页面显示早一天」。新增 `util::permalink_slug_from_segments` 把路径段解析回 slug（日期段要求数字、`%postname%` 必须末段、`%category%`/`%post_id%` 等未支持标签与混排返回 `None`），并新增三段 `/{a}/{b}/{c}`、四段 `/{a}/{b}/{c}/{d}` 路由、给两段 `/{base}/{slug}` 加数字首段分支 —— 此前日期型结构只生成不用，点进去是 404。`Invoke-DateDisplayAcceptance.ps1` 扩到 25 项断言：`/%year%/%monthnum%/%day%/%postname%/` 下前台链接为 `/2027/1/2/<slug>` 且可访问，偏移改 0 后回到 UTC 日期。
- 接口日期口径对齐 WP REST（#11 后置项）：`PostListItem` / `PostDetail` 新增 `date_gmt` / `modified_gmt`（库内 UTC 原值），`date` / `modified` 改为站点本地时间（按 `gmt_offset` 换算）。页面展示统一改从 `*_gmt` 换算，避免接口本地化后二次偏移。`Invoke-DateDisplayAcceptance.ps1` 补充接口断言：偏移 8 时 `/api/posts` 与 `/api/posts/{slug}` 的 `date` 为本地 `04:00`、`date_gmt` 为 UTC `20:00`，偏移改 0 后接口 `date` 回到 UTC 原值，共 19 项断言全 PASS。
- 评论审核判定收口：`decide_comment_verdict` 原来的「豁免命中 → 通过 / 其余 → 通过」两个分支内容相同（clippy 报 4 条同分支 / 恒 true 警告），意味着 `comment_previously_approved` 与已批准历史从来没参与过判定。现改写为显式 `needs_review = 手动审核 || 超链接阈值 || 审核关键词`，命中 `disallowed_keys` 仍覆盖为垃圾；两个豁免入参改为 `_previously_approved` / `_has_approved_history` 保留不参与判定，并补 `comment_verdict_moderation_ignores_history_exemption` 单测锁定「手动审核开启时豁免与历史都不改变结果」。行为不变，clippy 警告归零。
- 展示侧时区统一（#11 后置项）：库内 `post_date` / `post_modified` / `comment_date` 一律存 UTC，页面改为按站点设置 `gmt_offset` 换算成本地时间再套 `date_format` / `time_format`。`src/date_fmt.rs` 新增 `to_local` 并把 `format_datetime` 改为带偏移入参；前台列表/详情/归档、后台仪表盘、文章列表、评论列表、修订对比与修订列表共 9 处展示点全部接线。新增 `scripts/Invoke-DateDisplayAcceptance.ps1`：同一 UTC 样本在 `gmt_offset=8` 显示次日 04:00、改为 `0` 后回到 UTC 原值，覆盖前台列表/详情/后台列表。
- 后台「定时」发布入口（#11）：编辑页与快速编辑新增「定时」状态与站点本地时间输入，新建缺时刻返回 400；新增 `src/site_time.rs` 按站点设置 `gmt_offset` 做本地 ↔ UTC 换算，`PostWriteRequest` 增加 `scheduled_at`，双侧 `upsert_post` / `update_post` 把时刻写入 `post_date` / `post_date_gmt`，录入时刻已过则直接落 `publish`，改期提交新时刻、未提交沿用原时刻。编辑页表单改为 JSON 提交（原先 `method=post` 的编码体直发 JSON 接口会被 415 拒掉）。新增 `scripts/Invoke-ScheduledPublishAcceptance.ps1` 覆盖换算、过期直发、缺时刻 400、编辑页回显、改期与前台不暴露。
- 定时发布真实库回归（#11）：新增 `scripts/Invoke-FuturePublishAcceptance.ps1`，插入「已到期文章 / 未到期文章 / 已到期页面」三行样本，反复请求触发请求级 tick，断言到期文章转 `publish` 且 `post_date` 保留原定时时刻、未到期文章与页面维持 `future`、转换后前台列表仍 200，最后按 `post_name` 清理样本；样本时刻按 UTC 生成，与应用侧 `now_datetime_string()` 同一时钟基线。脚本命名符合 `Invoke-*Acceptance.ps1`，由 `Invoke-Gate.ps1 -Regression` 自动纳入 S2。

### 破坏性变更

- 无。

## [0.1.0] - 2026-12-30

### 新增

- 首个可用版本；范围见 README 与 `docs/`。
