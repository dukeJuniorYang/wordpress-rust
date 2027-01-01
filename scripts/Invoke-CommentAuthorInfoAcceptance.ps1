<#
.SYNOPSIS
  真实 MySQL 库上的评论作者信息落库与作者回退链回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 F5 切片（对齐 WP `comment.php` 采集口径与 `the_author()` 回退链最小口径）：
    1. 作者回退链：`/api/author/{nicename}` 在 usermeta 缺表 / 缺元数据时容错，
       显示名回退 `wp_users.display_name`，不报 500；
    2. 访客评论提交：表单 email/url 落库，服务端采集直连 IP 与 User-Agent 落库；
    3. 前台 / API 去敏：公开响应不回显邮箱、IP、UA；
    4. 清理：按 ID 删除临时评论，文章评论计数回退基线，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

  备注：既有运行库可能尚未重建卷、缺 `wp_usermeta` 表；此场景由仓库层容错返回空
  元数据映射，脚本只断言回退到 display_name，不要求昵称 / 名 / 姓元数据存在。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentAuthorInfoAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$OpenSlug = "hello-wordpress-rust",
    [string]$AuthorNicename = "admin",
    [string]$MarkerAuthor = "reg-author-info",
    [string]$MarkerEmail = "reg-author@example.test",
    [string]$MarkerUrl = "https://example.test/~reg",
    [string]$MarkerAuthorXff = "reg-author-xff",
    [string]$MarkerEmailXff = "reg-author-xff@example.test",
    [string]$ForgedXff = "203.0.113.99",
    [string]$MarkerAgent = "wp-rust-regression/1.0"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdCommentId = 0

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

function Get-TextScalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($null -eq $line) { return "" }
    return $line.Trim()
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

function Post-CommentForm([string]$slug, [string]$author, [string]$email, [string]$url, [string]$xff = "") {
    $body = "author=" + [uri]::EscapeDataString($author) +
        "&email=" + [uri]::EscapeDataString($email) +
        "&url=" + [uri]::EscapeDataString($url) +
        "&content=" + [uri]::EscapeDataString("author-info regression note")
    $headers = @{ "User-Agent" = $MarkerAgent }
    if (-not [string]::IsNullOrEmpty($xff)) { $headers["X-Forwarded-For"] = $xff }
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/posts/$slug/comments" `
        -ContentType "application/x-www-form-urlencoded" -Body $body `
        -Headers $headers -MaximumRedirection 0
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
$baselineComments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments;"
$openPostId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$OpenSlug';"
$baselineCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
$dbDisplayName = Get-TextScalar "SELECT display_name FROM ${TablePrefix}users WHERE user_nicename='$AuthorNicename' LIMIT 1;"
$usermetaExists = Get-Scalar "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='$DbName' AND table_name='${TablePrefix}usermeta';"
$originalPreviouslyApproved = Get-Option "comment_previously_approved"
# 关闭「曾批准作者豁免」：本脚本的临时访客无已批准历史，WP 默认开启时评论会入待审而不可见；
# 待审口径由 Invoke-CommentExemptionAcceptance.ps1 覆盖，此处只验证落库与去敏。
Set-Option "comment_previously_approved" "0"
Write-Host "基线：评论 $baselineComments 条，文章 $openPostId 计数 $baselineCount，usermeta 表存在=$($usermetaExists -gt 0)"

# 3. 作者回退链：API 容错返回 display_name（缺 usermeta 时不报错）
try {
    $resp = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/api/author/$AuthorNicename"
    Assert-True ($resp.StatusCode -eq 200) "作者 API /api/author/$AuthorNicename 返回 200"
    $json = $resp.Content | ConvertFrom-Json
    $apiName = [string]$json.author.display_name
    Assert-True ($apiName -eq $dbDisplayName) "作者显示名回退 wp_users.display_name（API=$apiName，库内=$dbDisplayName）"
} catch {
    Assert-True $false "作者 API 读取失败：$($_.Exception.Message)"
}

# 4. 提交带邮箱 / 网址的评论（自定义 UA）
try {
    $resp = Post-CommentForm $OpenSlug $MarkerAuthor $MarkerEmail $MarkerUrl
    Assert-True $false "评论提交应 303 跳转，实际 $($resp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 303) "评论提交 303 跳转（实际 $code）"
}

# 5. 数据库核验：邮箱 / 网址 / IP / UA 落库
$createdCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$MarkerAuthor' ORDER BY comment_ID DESC LIMIT 1;"
Assert-True ($createdCommentId -gt 0) "临时评论已写入 wp_comments（id=$createdCommentId）"

if ($createdCommentId -gt 0) {
    $dbEmail = Get-TextScalar "SELECT comment_author_email FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;"
    $dbUrl = Get-TextScalar "SELECT comment_author_url FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;"
    $dbIp = Get-TextScalar "SELECT comment_author_IP FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;"
    $dbAgent = Get-TextScalar "SELECT comment_agent FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;"
    Assert-True ($dbEmail -eq $MarkerEmail) "评论邮箱落库（$dbEmail）"
    Assert-True ($dbUrl -eq $MarkerUrl) "评论网址落库（$dbUrl）"
    Assert-True ($dbAgent -eq $MarkerAgent) "评论 UA 落库（$dbAgent）"
    Assert-True (-not [string]::IsNullOrWhiteSpace($dbIp)) "评论直连 IP 已采集（$dbIp）"
}

# 5.6 默认不信任代理：伪造 XFF 头不参与 IP 采集，落库仍为直连地址
try {
    [void](Post-CommentForm $OpenSlug $MarkerAuthorXff $MarkerEmailXff "" $ForgedXff)
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 303) "XFF 评论提交 303 跳转（实际 $code）"
}
$xffCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$MarkerAuthorXff' ORDER BY comment_ID DESC LIMIT 1;"
if ($xffCommentId -gt 0) {
    $xffDbIp = Get-TextScalar "SELECT comment_author_IP FROM ${TablePrefix}comments WHERE comment_ID=$xffCommentId;"
    Assert-True (-not [string]::IsNullOrWhiteSpace($xffDbIp)) "XFF 评论直连 IP 已采集（$xffDbIp）"
    Assert-True ($xffDbIp -ne $ForgedXff) "默认不信任代理，伪造 XFF 未落库（落库 $xffDbIp）"
}

# 6. 公开响应去敏：API 详情与前台页面不回显邮箱 / IP / UA
try {
    $detail = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/api/posts/$OpenSlug"
    $body = $detail.Content
    Assert-True (-not $body.Contains($MarkerEmail)) "API 详情不回显评论邮箱"
    Assert-True (-not $body.Contains($MarkerUrl)) "API 详情不回显评论网址"
    Assert-True (-not $body.Contains($MarkerAgent)) "API 详情不回显评论 UA"
    Assert-True ($body.Contains($MarkerAuthor)) "API 详情仍展示评论作者名"
} catch {
    Assert-True $false "读取文章 API 详情失败：$($_.Exception.Message)"
}

try {
    $page = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/posts/$OpenSlug"
    $body = $page.Content
    Assert-True (-not $body.Contains($MarkerEmail)) "前台页面不回显评论邮箱"
    Assert-True (-not $body.Contains($MarkerAgent)) "前台页面不回显评论 UA"
} catch {
    Assert-True $false "读取文章前台页面失败：$($_.Exception.Message)"
}

# 7. 清理：按 ID 删除临时评论并回退文章计数
try {
    if ($createdCommentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$MarkerAuthor';" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$MarkerAuthorXff';" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
} finally {
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
    Restore-Option "comment_previously_approved" $originalPreviouslyApproved
}

# 8. 基线回退核验
$commentsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments;"
$countRestored = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
Assert-True ($commentsAfter -eq $baselineComments) "评论数量回退基线（基线 $baselineComments，当前 $commentsAfter）"
Assert-True ($countRestored -eq $baselineCount) "文章评论计数回退基线（基线 $baselineCount，当前 $countRestored）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
