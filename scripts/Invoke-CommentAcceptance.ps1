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

  说明：本脚本测「新访客直过」通路，运行期显式关闭 `comment_previously_approved`（WP 默认开启时
  无已批准历史的新访客应入待审，该口径由 Invoke-CommentExemptionAcceptance.ps1 覆盖），结束恢复原值。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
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
$childCommentId = 0
$orphanCommentId = 0
$escapedChildAuthor = ""
$escapedChildContent = ""
$escapedOrphanAuthor = ""
$escapedOrphanContent = ""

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

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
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

function Post-CommentForm([string]$slug, [string]$author, [string]$content, [int64]$parentId = 0) {
    $body = "author=" + [uri]::EscapeDataString($author) + "&content=" + [uri]::EscapeDataString($content)
    if ($parentId -gt 0) { $body += "&comment_parent=" + $parentId }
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
$originalPreviouslyApproved = Get-Option "comment_previously_approved"
# 关闭「曾批准作者豁免」：本脚本验证的是无历史新访客直过通路（WP 默认开启时该场景应待审）。
Set-Option "comment_previously_approved" "0"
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
    Assert-True ($detail.Content -match '<img class="avatar" src="https://www\.gravatar\.com/avatar/') "评论头像走 Gravatar 渲染"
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

# 6.1 提交子评论（挂在父评论下），核验 parent_id 归属
$childAuthor = "回归子评论"
$childContent = "回复父级的临时留言"
try {
    Post-CommentForm $OpenSlug $childAuthor $childContent $createdCommentId | Out-Null
} catch {
    # 303 跳转由异常通道捕获，此处只需落库结果
}
$escapedChildAuthor = $childAuthor.Replace("'", "''")
$escapedChildContent = $childContent.Replace("'", "''")
$childCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$escapedChildAuthor' AND comment_content='$escapedChildContent' ORDER BY comment_ID DESC LIMIT 1;"
Assert-True ($childCommentId -gt 0) "子评论已落库（id=$childCommentId）"
$childParent = Get-Scalar "SELECT comment_parent FROM ${TablePrefix}comments WHERE comment_ID=$childCommentId;"
Assert-True ($childParent -eq $createdCommentId) "子评论挂在父评论下（parent=$childParent，期望 $createdCommentId）"

# 6.2 提交指向不存在父评论的回复，应回落为顶级评论（parent_id=0）
$orphanAuthor = "回归孤儿回复"
$orphanContent = "指向不存在父级的临时留言"
try {
    Post-CommentForm $OpenSlug $orphanAuthor $orphanContent 999999999 | Out-Null
} catch { }
$escapedOrphanAuthor = $orphanAuthor.Replace("'", "''")
$escapedOrphanContent = $orphanContent.Replace("'", "''")
$orphanCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$escapedOrphanAuthor' AND comment_content='$escapedOrphanContent' ORDER BY comment_ID DESC LIMIT 1;"
Assert-True ($orphanCommentId -gt 0) "非法父级回复已落库（id=$orphanCommentId）"
$orphanParent = Get-Scalar "SELECT comment_parent FROM ${TablePrefix}comments WHERE comment_ID=$orphanCommentId;"
Assert-True ($orphanParent -eq 0) "父评论不存在时回落顶级评论（parent=$orphanParent，期望 0）"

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
    foreach ($cid in @($createdCommentId, $childCommentId, $orphanCommentId)) {
        if ($cid -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$cid;" | Out-Null
        }
    }
    # 兜底：清理任何残留标记评论
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$escapedAuthor' AND comment_content='$escapedContent';" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$escapedChildAuthor' AND comment_content='$escapedChildContent';" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author='$escapedOrphanAuthor' AND comment_content='$escapedOrphanContent';" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
} finally {
    # 即便中断也尝试回退计数与豁免开关，避免基线漂移
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
    Restore-Option "comment_previously_approved" $originalPreviouslyApproved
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
