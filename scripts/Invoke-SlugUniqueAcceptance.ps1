<#
.SYNOPSIS
  真实 MySQL 库上的文章 slug 唯一性编号追加回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建文章 A，指定 slug=reg-slug-x，回读 slug 保持原值；
    3. 新建文章 B 使用相同 slug，回读 slug 应追加为 reg-slug-x-2；
    4. 清理两篇临时文章及其关系、元数据，user_pass 回退占位符，基线无残留。

  口径：冲突范围为同 post_type、post_name 相同、排除自身；编号对齐 WP 由 -2 起递增。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-SlugUniqueAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$MarkerSlug = "reg-slug-x"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdIds = @()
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

function Get-SlugById([int64]$id) {
    $list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
    $row = $list.posts | Where-Object { $_.id -eq $id }
    if ($null -eq $row) { return $null }
    return $row.slug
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
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Write-Host "基线：文章 $baselinePosts"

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

# 5. 第一篇：slug 不冲突，保持原值
$payloadA = @{
    title       = "slug 冲突文章 A"
    content     = "正文 A"
    excerpt     = ""
    slug        = $MarkerSlug
    status      = "draft"
    post_type   = "post"
    comment_status = "open"
    terms       = @()
}
$createdA = Post-Json "/admin/api/posts/new" $payloadA
Assert-True ($createdA.id -gt 0) "新建文章 A 返回 ID（id=$($createdA.id)）"
$createdIds += [int64]$createdA.id
$slugA = Get-SlugById ([int64]$createdA.id)
Assert-True ($slugA -eq $MarkerSlug) "第一篇 slug 保持原值（实际 $slugA）"

# 6. 第二篇：同 slug 冲突，应追加 -2
$payloadB = @{
    title       = "slug 冲突文章 B"
    content     = "正文 B"
    excerpt     = ""
    slug        = $MarkerSlug
    status      = "draft"
    post_type   = "post"
    comment_status = "open"
    terms       = @()
}
$createdB = Post-Json "/admin/api/posts/new" $payloadB
Assert-True ($createdB.id -gt 0) "新建文章 B 返回 ID（id=$($createdB.id)）"
$createdIds += [int64]$createdB.id
$slugB = Get-SlugById ([int64]$createdB.id)
Assert-True ($slugB -eq "$MarkerSlug-2") "第二篇 slug 追加编号（实际 $slugB）"

# 7. 清理：永久删除临时文章及其关系、元数据
try {
    foreach ($id in $createdIds) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE 'reg-slug-x%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE 'reg-slug-x%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE 'reg-slug-x%';" | Out-Null
} finally {
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 8. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
