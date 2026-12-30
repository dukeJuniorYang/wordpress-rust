<#
.SYNOPSIS
  真实 MySQL 库上的前台评论最小链路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 开放评论的文章详情页展示评论表单；
    2. 访客提交评论落库（已审口径），303 回详情页，新评论前台可见；
    3. 文章评论计数同步 +1；
    4. 评论关闭文章提交返回 403；不存在文章提交返回 404；空字段返回 400；
    5. 清理：删除临时评论并把评论计数回退基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$OpenSlug = "hello-wordpress-rust",
    [string]$ClosedSlug = "third-post-oldest",
    [string]$MarkerAuthor = "回归访客",
    [string]$MarkerContent = "回归临时评论"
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
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", $DbUser, "-p$DbPassword", $DbName,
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

function Post-CommentForm([string]$slug, [string]$author, [string]$content) {
    $body = "author=" + [uri]::EscapeDataString($author) + "&content=" + [uri]::EscapeDataString($content)
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/posts/$slug/comments" `
        -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0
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
Write-Host "基线：评论 $baselineComments 条，开放文章 $openPostId 评论计数 $baselineCount"

# 3. 详情页应展示评论表单
try {
    $detail = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/posts/$OpenSlug"
    Assert-True ($detail.Content -match "/posts/$OpenSlug/comments") "开放文章详情页包含评论提交表单"
} catch {
    Assert-True $false "读取开放文章详情页失败：$($_.Exception.Message)"
}

# 4. 提交评论（303 跳转）
try {
    $resp = Post-CommentForm $OpenSlug $MarkerAuthor $MarkerContent
    Assert-True $false "评论提交应 303 跳转，实际 $($resp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303) "评论提交 303 跳转（实际 $code）"
    Assert-True ($location -eq "/posts/$OpenSlug") "跳回文章详情页（Location=$location）"
}

# 5. 回读详情页应看到新评论
try {
    $detail = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/posts/$OpenSlug"
    Assert-True ($detail.Content -match [regex]::Escape($MarkerAuthor)) "新评论作者在前台列表可见"
    Assert-True ($detail.Content -match [regex]::Escape($MarkerContent)) "新评论内容在前台列表可见"
} catch {
    Assert-True $false "回读评论详情页失败：$($_.Exception.Message)"
}

# 6. 数据库核验：已审评论落库且计数 +1
$escapedAuthor = $MarkerAuthor.Replace("'", "''")
$escapedContent = $MarkerContent.Replace("'", "''")
$createdCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$escapedAuthor' AND comment_content='$escapedContent' ORDER BY comment_ID DESC LIMIT 1;"
Assert-True ($createdCommentId -gt 0) "临时评论已写入 wp_comments（id=$createdCommentId）"

$approved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId AND comment_approved='1' AND comment_type='comment';"
Assert-True ($approved -eq 1) "新评论为已批准 comment 类型"

$countAfter = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
Assert-True ($countAfter -eq $baselineCount + 1) "文章评论计数同步 +1（基线 $baselineCount，当前 $countAfter）"

# 7. 关闭评论文章提交返回 403
try {
    $resp = Post-CommentForm $ClosedSlug $MarkerAuthor $MarkerContent
    Assert-True $false "关闭评论文章提交应 403，实际 $($resp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 403) "关闭评论文章提交返回 403（实际 $code）"
}

# 8. 不存在文章提交返回 404
try {
    $resp = Post-CommentForm "no-such-post-slug" $MarkerAuthor $MarkerContent
    Assert-True $false "不存在文章提交应 404，实际 $($resp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在文章提交返回 404（实际 $code）"
}

# 9. 空字段返回 400
try {
    $resp = Post-CommentForm $OpenSlug "" ""
    Assert-True $false "空字段提交应 400，实际 $($resp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 400) "空字段提交返回 400（实际 $code）"
}

# 10. 清理：删除临时评论并回退评论计数
try {
    if ($createdCommentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$createdCommentId;" | Out-Null
    }
    # 兜底：清理任何残留标记评论
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$escapedAuthor' AND comment_content='$escapedContent';" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
} finally {
    # 即便中断也尝试回退计数，避免基线漂移
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
}

# 11. 基线回退核验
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
