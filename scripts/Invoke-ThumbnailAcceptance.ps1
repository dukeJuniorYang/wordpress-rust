<#
.SYNOPSIS
  真实 MySQL 库上的文章特色封面（_thumbnail_id）挂接/换绑/解绑/非法附件回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建文章不传封面字段，核验无 _thumbnail_id postmeta；
    3. 编辑文章挂到基线附件，回读 _thumbnail_id 为该附件 ID；
    4. 编辑文章传 0 解绑，核验 _thumbnail_id postmeta 行被清除；
    5. 挂接不存在的附件 ID 返回 400；
    6. 清理临时文章及其关系、元数据，user_pass 回退占位符，基线无残留。

  口径：None（未提交字段）保留既有封面；Some(0) 解绑；Some(n>0) 须为存在的 attachment 附件。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-ThumbnailAcceptance.ps1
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
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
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

function Get-Header($response, [string]$name) {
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

function Get-ThumbnailMeta([int64]$postId) {
    $line = Invoke-MysqlSql "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$postId AND meta_key='_thumbnail_id' LIMIT 1;" | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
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
$baselineThumbMeta = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE meta_key='_thumbnail_id';"
$attachmentId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_type='attachment' ORDER BY ID LIMIT 1;"
Write-Host "基线：文章 $baselinePosts，封面 postmeta $baselineThumbMeta，基线附件 $attachmentId"
Assert-True ($attachmentId -gt 0) "基线库存在可选用的附件"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$createdId = 0
try {
    # 4. 登录
    try {
        $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
        $login = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
        Assert-True $false "登录应跳转，实际 $($login.StatusCode)"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-Header $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 5. 新建文章，不传封面字段，核验无 _thumbnail_id。
    $newPayload = @{
        title       = "封面回归临时文章"
        content     = "正文"
        excerpt     = ""
        slug        = "reg-thumbnail-post"
        status      = "draft"
        post_type   = "post"
        comment_status = "open"
        terms       = @()
    }
    $created = Post-Json "/admin/api/posts/new" $newPayload
    Assert-True ($created.id -gt 0) "新建文章返回 ID（id=$($created.id)）"
    $createdId = [int64]$created.id
    Assert-True ((Get-ThumbnailMeta $createdId) -eq 0) "新建未传封面时无 _thumbnail_id"

    # 6. 挂到基线附件，核验落库为该附件 ID。
    $attachPayload = @{
        title       = "封面回归临时文章"
        content     = "正文"
        excerpt     = ""
        slug        = "reg-thumbnail-post"
        status      = "draft"
        post_type   = "post"
        comment_status = "open"
        terms       = @()
        thumbnail_id = $attachmentId
    }
    Post-Json "/admin/api/posts/$createdId/edit" $attachPayload | Out-Null
    Assert-True ((Get-ThumbnailMeta $createdId) -eq $attachmentId) "挂封面后 _thumbnail_id=$attachmentId"

    # 7. 传 0 解绑，核验 postmeta 行被清除。
    $unbindPayload = $attachPayload.Clone()
    $unbindPayload.thumbnail_id = 0
    Post-Json "/admin/api/posts/$createdId/edit" $unbindPayload | Out-Null
    Assert-True ((Get-ThumbnailMeta $createdId) -eq 0) "解绑后 _thumbnail_id postmeta 已清除"

    # 8. 挂不存在的附件 ID，期望 400。
    $badPayload = $attachPayload.Clone()
    $badPayload.thumbnail_id = 999999
    $badOk = $false
    try {
        Post-Json "/admin/api/posts/$createdId/edit" $badPayload | Out-Null
        $badOk = $true
    } catch {
        $badCode = $_.Exception.Response.StatusCode.value__
        Assert-True ($badCode -eq 400) "非法附件 ID 返回 400（实际 $badCode）"
    }
    Assert-True (-not $badOk) "非法附件 ID 不应写入成功"
} finally {
    # 9. 清理临时文章及其关系、元数据。
    if ($createdId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_parent=$createdId AND post_type='revision';" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdId;" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 10. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$thumbAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE meta_key='_thumbnail_id';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($thumbAfter -eq $baselineThumbMeta) "封面 postmeta 数量回退基线（基线 $baselineThumbMeta，当前 $thumbAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
