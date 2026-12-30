<#
.SYNOPSIS
  真实 MySQL 库上的后台文章回收站 / 永久删除链路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建临时文章 → 后台列表可查；
    3. 移入回收站：DB 状态置为 trash，后台 status=trash 列表可查；
    4. 回收站恢复：trash 文章可恢复为 publish，非回收站文章再次恢复返回 400；
    5. 永久删除：文章行、postmeta、term_relationships 一并清除，后台列表移除；
    6. 不存在文章移入回收站 / 恢复 / 永久删除均返回 404；
    7. 清理：兜底删除残留临时文章与关联元数据、关系，user_pass 回退占位符，基线无残留。

  暂缓边界：恢复仅回退为 publish（不保留删除前的 draft 等原状态）；永久删除不级联删除评论，也不删除 uploads 物理文件。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-PostTrashAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-trash-post"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdPostId = 0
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

# 2. 基线采集
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselineRel = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
$baselineMeta = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta;"
Write-Host "基线：文章 $baselinePosts，关系 $baselineRel，文章元数据 $baselineMeta"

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

# 5. 新建临时文章
$postPayload = @{
    title       = "回收站临时文章"
    content     = "回收站回归脚本生成的临时正文"
    excerpt     = "回收站临时摘要"
    slug        = $MarkerSlug
    status      = "draft"
    post_type   = "post"
    comment_status = "open"
    terms       = @()
}
$created = Post-Json "/admin/api/posts/new" $postPayload
Assert-True ($created.id -gt 0) "新建文章返回 201 与 ID（id=$($created.id)）"
$createdPostId = [int64]$created.id

$adminPosts = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
$postExists = $adminPosts.posts | Where-Object { $_.id -eq $createdPostId }
Assert-True ($null -ne $postExists) "新建文章出现在后台列表"

# 6. 移入回收站
$trashed = Post-Json "/admin/api/posts/$createdPostId/trash" @{}
Assert-True ($trashed.status -eq "trashed") "移入回收站返回 trashed（id=$($trashed.id)）"

$dbStatus = (Invoke-MysqlSql "SELECT post_status FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
Assert-True ($dbStatus -eq "trash") "DB 文章状态置为 trash（实际 $dbStatus）"

$trashList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts?status=trash" -Headers @{ Cookie = $sessionCookie }
$trashRow = $trashList.posts | Where-Object { $_.id -eq $createdPostId }
Assert-True ($null -ne $trashRow) "回收站列表可查到该文章"

# 7. 回收站恢复
$restored = Post-Json "/admin/api/posts/$createdPostId/restore" @{}
Assert-True ($restored.status -eq "restored") "恢复返回 restored（id=$($restored.id)）"
$dbRestored = (Invoke-MysqlSql "SELECT post_status FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
Assert-True ($dbRestored -eq "publish") "恢复后 DB 状态回退为 publish（实际 $dbRestored）"

# 7b. 非回收站文章再次恢复应返回 400
try {
    Post-Json "/admin/api/posts/$createdPostId/restore" @{} | Out-Null
    Assert-True $false "对非回收站文章恢复应返回 400"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 400) "非回收站文章恢复返回 400（实际 $code）"
}

# 8. 永久删除
$deleted = Post-Json "/admin/api/posts/$createdPostId/delete" @{}
Assert-True ($deleted.status -eq "deleted") "永久删除返回 deleted（id=$($deleted.id)）"

$rowLeft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$createdPostId;"
Assert-True ($rowLeft -eq 0) "文章行已从 wp_posts 移除（残留 $rowLeft）"
$relLeft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;"
Assert-True ($relLeft -eq 0) "文章关系已清理（残留 $relLeft）"
$metaLeft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId;"
Assert-True ($metaLeft -eq 0) "文章元数据已清理（残留 $metaLeft）"

$adminAfter = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
$stillThere = $adminAfter.posts | Where-Object { $_.id -eq $createdPostId }
Assert-True ($null -ne $stillThere -eq $false) "永久删除后后台列表不再包含该文章"

# 8. 不存在文章返回 404
try {
    Post-Json "/admin/api/posts/999999/trash" @{}
    Assert-True $false "不存在文章移入回收站应 404"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在文章移入回收站返回 404（实际 $code）"
}
try {
    Post-Json "/admin/api/posts/999999/restore" @{}
    Assert-True $false "不存在文章恢复应 404"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在文章恢复返回 404（实际 $code）"
}
try {
    Post-Json "/admin/api/posts/999999/delete" @{}
    Assert-True $false "不存在文章永久删除应 404"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在文章永久删除返回 404（实际 $code）"
}

# 9. 清理：兜底删除残留临时文章及其关系、元数据
try {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null
} finally {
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
