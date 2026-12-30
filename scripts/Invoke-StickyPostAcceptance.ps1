<#
.SYNOPSIS
  真实 MySQL 库上的粘性文章（置顶）链路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建两篇临时已发布文章 P1 / P2，按日期 / ID 倒序 P2 在 P1 之前；
    3. 置顶 P1：`POST /admin/api/posts/{id}/sticky` 返回 `status=sticky`，
       前台 `/api/posts` 列表中 P1 排到 P2 之前；
    4. 取消置顶：`POST /admin/api/posts/{id}/unsticky` 返回 `status=unsticky`，前台顺序恢复日期 / ID 倒序；
    5. 不存在文章切换置顶返回 404；
    6. 清理：永久删除两篇临时文章、回退基线 `sticky_posts` 选项、user_pass 回退占位符，基线无残留。

  存储口径：粘性文章 ID 以逗号分隔存入 `wp_options.option_name='sticky_posts'`；
  粘性排序只作用于前台普通 post 列表（`/api/posts`），后台列表、作者 / 分类 / 标签归档不强制置顶。

  暂缓边界：粘性文章不单独从常规分页计数中剔除（与 WP 首页口径略有差异）；不提供置顶时间排序。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

  说明：本脚本先于实现落地，用于锁定验收口径；未接通 `/sticky` 端点前相关断言会失败，属预期。

.EXAMPLE
  pwsh -File scripts/Invoke-StickyPostAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$MarkerSlugA = "acceptance-sticky-post-a",
    [string]$MarkerSlugB = "acceptance-sticky-post-b"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$postIdA = 0
$postIdB = 0
$sessionCookie = $null

function Assert-True([bool]$condition, [string]$message) {
    if ($condition) {
        Write-Host "[PASS] $message" -ForegroundColor Green
    } else {
        Write-Host "[FAIL] $message" -ForegroundColor Red
        $script:failures.Add($message)
    }
}

function Invoke-MysqlSql([string]$sql) {
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", "root", "-p$DbRootPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & docker @mysqlArgs
}

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
}

function Post-Json([string]$path, $body) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl$path" `
        -ContentType "application/json" `
        -Body ($body | ConvertTo-Json -Depth 8) `
        -Headers @{ Cookie = $sessionCookie }
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线采集：文章数、关系数、元数据数、基线 sticky_posts 选项
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselineRel = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
$baselineMeta = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta;"
$baselineStickyRow = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';" | Select-Object -Last 1)
$baselineSticky = if ($null -eq $baselineStickyRow) { "" } else { $baselineStickyRow.Trim() }
Write-Host "基线：文章 $baselinePosts，关系 $baselineRel，元数据 $baselineMeta，sticky_posts='$baselineSticky'"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

# 4. 登录
try {
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    $login = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
        -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
    Assert-True $false "登录应跳转，实际 $($login.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
    Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
    Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
    $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
}

# 辅助：新建一篇已发布临时文章
function New-TempPost([string]$slug, [string]$title) {
    $payload = @{
        title          = $title
        content        = "粘性置顶回归脚本生成的临时正文"
        excerpt        = "临时摘要"
        slug           = $slug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Post-Json "/admin/api/posts/new" $payload
    Assert-True ($created.id -gt 0) "新建文章 $slug 返回 ID（id=$($created.id)）"
    return [int64]$created.id
}

# 辅助：读取前台列表中某 slug 的下标（找不到返回 -1）
function Get-PostIndex([string]$slug) {
    $list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/api/posts" -Headers @{ Cookie = $sessionCookie }
    for ($i = 0; $i -lt $list.posts.Count; $i++) {
        if ($list.posts[$i].slug -eq $slug) { return $i }
    }
    return -1
}

try {
    # 5. 新建两篇临时文章（A 先建、B 后建；默认日期/ID 倒序 B 在 A 前）
    $postIdA = New-TempPost $MarkerSlugA "粘性置顶临时文章 A"
    $postIdB = New-TempPost $MarkerSlugB "粘性置顶临时文章 B"

    $indexA0 = Get-PostIndex $MarkerSlugA
    $indexB0 = Get-PostIndex $MarkerSlugB
    Assert-True ($indexA0 -ge 0 -and $indexB0 -ge 0) "两篇临时文章均出现在前台列表（A=$indexA0，B=$indexB0）"
    Assert-True ($indexB0 -le $indexA0) "置顶前默认倒序 B 不在 A 之后（A=$indexA0，B=$indexB0）"

    # 6. 置顶 A
    $sticky = Post-Json "/admin/api/posts/$postIdA/sticky" @{}
    Assert-True ($sticky.status -eq "sticky") "置顶返回 sticky（id=$($sticky.id)）"

    $dbStickyAfter = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';" | Select-Object -Last 1)
    Assert-True ($null -ne $dbStickyAfter -and "$dbStickyAfter" -match "(^|,)$postIdA(,|$)") "DB sticky_posts 包含 A（实际 '$dbStickyAfter'）"

    $indexA1 = Get-PostIndex $MarkerSlugA
    $indexB1 = Get-PostIndex $MarkerSlugB
    Assert-True ($indexA1 -ge 0 -and $indexB1 -ge 0) "置顶后两篇文章仍在前台列表（A=$indexA1，B=$indexB1）"
    Assert-True ($indexA1 -lt $indexB1) "置顶后 A 排到 B 之前（A=$indexA1，B=$indexB1）"

    # 7. 取消置顶 A
    $unsticky = Post-Json "/admin/api/posts/$postIdA/unsticky" @{}
    Assert-True ($unsticky.status -eq "unsticky") "取消置顶返回 unsticky（id=$($unsticky.id)）"

    $dbStickyAfter2 = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';" | Select-Object -Last 1)
    $stickyLeft = if ($null -eq $dbStickyAfter2) { "" } else { "$dbStickyAfter2".Trim() }
    Assert-True ($stickyLeft -notmatch "(^|,)$postIdA(,|$)") "取消置顶后 DB sticky_posts 不再包含 A（实际 '$stickyLeft'）"

    $indexA2 = Get-PostIndex $MarkerSlugA
    $indexB2 = Get-PostIndex $MarkerSlugB
    Assert-True ($indexB2 -le $indexA2) "取消置顶后顺序恢复日期/ID 倒序（A=$indexA2，B=$indexB2）"

    # 8. 不存在文章切换置顶返回 404
    try {
        Post-Json "/admin/api/posts/999999/sticky" @{}
        Assert-True $false "不存在文章置顶应返回 404"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "不存在文章置顶返回 404（实际 $code）"
    }
}
finally {
    # 9. 清理：永久删除两篇临时文章及其关系、元数据；回退基线 sticky_posts 选项
    foreach ($slug in @($MarkerSlugA, $MarkerSlugB)) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$slug');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$slug');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$slug';" | Out-Null
    }
    if ([string]::IsNullOrEmpty($baselineSticky)) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}options WHERE option_name='sticky_posts';" | Out-Null
    } else {
        $escapedBaseline = $baselineSticky.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$escapedBaseline' WHERE option_name='sticky_posts';" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 10. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$relAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
$metaAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta;"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($relAfter -eq $baselineRel) "关系数量回退基线（基线 $baselineRel，当前 $relAfter）"
Assert-True ($metaAfter -eq $baselineMeta) "文章元数据数量回退基线（基线 $baselineMeta，当前 $metaAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
