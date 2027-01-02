<#
.SYNOPSIS
  真实 MySQL 库上的页面层级与博客页分发回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 F4 切片（对齐 WP 静态首页 / 独立博客页口径）：
    1. 新建一个临时发布页面充当 `page_for_posts`；`show_on_front=page`、
       `page_on_front=<既有页面>`、`page_for_posts=<临时页面>`；
    2. 访问临时页面 slug：HTML 与 JSON 均被守卫拦截，渲染文章列表（而非静态页）；
    3. 访问既有静态页面：仍渲染静态页，不进入文章列表；
    4. 访问首页：按 `page_on_front` 渲染静态页；
    5. 清理临时页面并回退三个站点选项原值，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-PageFrontPageAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$ExistingPageSlug = "about-page",
    [int64]$ExistingPageId = 5
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$tempPageId = 0

# 临时页面全部使用 ASCII 标题/内容，避免中文经 stdin 落库编码导致按名清理失效。
$tempSlug = "reg-blog-page"
$tempMarker = "TEMP_BLOG_PAGE_MARKER"

function Assert-True([bool]$condition, [string]$message) {
    if ($condition) {
        Write-Host "[PASS] $message" -ForegroundColor Green
    } else {
        Write-Host "[FAIL] $message" -ForegroundColor Red
        $script:failures.Add($message)
    }
}

function Invoke-MysqlSql([string]$sql) {
    Invoke-DbQuery $sql
}

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-Option([string]$name) {
    $line = Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='$name';" | Select-Object -Last 1
    if ($null -eq $line) { return $null }
    return $line.Trim()
}

function Set-Option([string]$name, [string]$value) {
    $escaped = $value.Replace("'", "''")
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}options (option_name, option_value, autoload) VALUES ('$name', '$escaped', 'yes') ON DUPLICATE KEY UPDATE option_value=VALUES(option_value);" | Out-Null
}

function Restore-Option([string]$name, $original) {
    if ($null -eq $original) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}options WHERE option_name='$name';" | Out-Null
    } else {
        $escaped = $original.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$escaped' WHERE option_name='$name';" | Out-Null
    }
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线采集
$originalFront = Get-Option "show_on_front"
$originalOnFront = Get-Option "page_on_front"
$originalForPosts = Get-Option "page_for_posts"
Write-Host "基线：show_on_front=$originalFront, page_on_front=$originalOnFront, page_for_posts=$originalForPosts"

try {
    # 3. 插入临时页面，配置静态首页 + 独立博客页
    Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}posts (
  post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt,
  post_status, comment_status, ping_status, post_password, post_name, to_ping, pinged,
  post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order,
  post_type, post_mime_type, comment_count
) VALUES (
  1, '2026-01-05 11:00:00', '2026-01-05 03:00:00', '$tempMarker', 'Reg Blog Page', '',
  'publish', 'closed', 'open', '', '$tempSlug', '', '',
  '2026-01-05 11:00:00', '2026-01-05 03:00:00', '', 0, 'http://localhost:8080/?page_id=0', 0,
  'page', '', 0
);
"@ | Out-Null
    $tempPageId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$tempSlug' ORDER BY ID DESC LIMIT 1;"
    Assert-True ($tempPageId -gt 0) "临时博客页已落库（id=$tempPageId）"

    Set-Option "show_on_front" "page"
    Set-Option "page_on_front" "$ExistingPageId"
    Set-Option "page_for_posts" "$tempPageId"

    # 4. 博客页守卫：HTML 渲染文章列表
    $blogHtml = Invoke-WebRequest -UseBasicParsing "$BaseUrl/$tempSlug"
    $blogIsList = $blogHtml.Content -match 'article class="post format-'
    $blogHasMarker = $blogHtml.Content -match $tempMarker
    Assert-True ($blogHtml.StatusCode -eq 200) "博客页 HTML 状态 200（实际 $($blogHtml.StatusCode)）"
    Assert-True $blogIsList "博客页 slug 渲染文章列表（命中文章条目）"
    Assert-True (-not $blogHasMarker) "博客页 slug 不渲染临时静态页内容"

    # 5. 博客页守卫：JSON 委托文章列表
    $blogApi = Invoke-WebRequest -UseBasicParsing "$BaseUrl/api/page/$tempSlug"
    $apiIsList = $blogApi.Content -match '"posts"'
    Assert-True ($blogApi.StatusCode -eq 200) "博客页 JSON 状态 200（实际 $($blogApi.StatusCode)）"
    Assert-True $apiIsList "博客页 JSON 返回文章列表结构"

    # 6. 既有静态页面：仍渲染静态页，不进入文章列表
    $staticPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/$ExistingPageSlug"
    $staticIsList = $staticPage.Content -match 'article class="post format-'
    Assert-True ($staticPage.StatusCode -eq 200) "既有静态页状态 200（实际 $($staticPage.StatusCode)）"
    Assert-True (-not $staticIsList) "既有静态页不进入文章列表"

    # 7. 首页：按 page_on_front 渲染静态页，不渲染文章列表
    $front = Invoke-WebRequest -UseBasicParsing "$BaseUrl/"
    $frontIsList = $front.Content -match 'article class="post format-'
    Assert-True ($front.StatusCode -eq 200) "首页状态 200（实际 $($front.StatusCode)）"
    Assert-True (-not $frontIsList) "静态首页渲染既有页面，不渲染文章列表"

    # 7b. 静态首页的 /page/N/：WP 把 `paged` 改写成页面自身 `page`（<!--nextpage--> 分页），
    # 正文没有分页标记时 `handle_404()` 判 404；本项目未实现多页文章，故一律 404。
    $frontPagedStatus = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/page/2/" | Out-Null
    } catch {
        $frontPagedStatus = $_.Exception.Response.StatusCode.value__
    }
    Assert-True ($frontPagedStatus -eq 404) "静态首页 /page/2/ 返回 404（实际 $frontPagedStatus）"
    # 7c. 旧查询串形态先规范化到路径形态（WP `redirect_canonical` 的 post paging 分支）
    $frontLegacyStatus = $null
    $frontLegacyLocation = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/?page=2" | Out-Null
    } catch {
        $frontLegacyStatus = $_.Exception.Response.StatusCode.value__
        $frontLegacyLocation = "$($_.Exception.Response.Headers.Location)"
    }
    Assert-True ($frontLegacyStatus -eq 301) "静态首页 /?page=2 返回 301（实际 $frontLegacyStatus）"
    Assert-True ($frontLegacyLocation -eq "/page/2/") "301 指向 /page/2/（实际 $frontLegacyLocation）"
} finally {
    # 8. 清理：按 ID 删除临时页面（兜底按 slug 删除），回退三个站点选项
    if ($tempPageId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$tempPageId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$tempSlug';" | Out-Null
    Restore-Option "show_on_front" $originalFront
    Restore-Option "page_on_front" $originalOnFront
    Restore-Option "page_for_posts" $originalForPosts
}

# 9. 基线回退核验
$tempAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name='$tempSlug';"
$frontAfter = Get-Option "show_on_front"
$onFrontAfter = Get-Option "page_on_front"
$forPostsAfter = Get-Option "page_for_posts"
Assert-True ($tempAfter -eq 0) "临时页面已清理（残留 $tempAfter）"
Assert-True ($frontAfter -eq $originalFront) "show_on_front 回退基线（$originalFront，当前 $frontAfter）"
Assert-True ($onFrontAfter -eq $originalOnFront) "page_on_front 回退基线（$originalOnFront，当前 $onFrontAfter）"
Assert-True ($forPostsAfter -eq $originalForPosts) "page_for_posts 回退基线（$originalForPosts，当前 $forPostsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
