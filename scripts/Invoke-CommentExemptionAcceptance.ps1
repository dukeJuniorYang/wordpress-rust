<#
.SYNOPSIS
  真实 MySQL 库上的评论豁免组合口径回归脚本（可复跑、自清理）。

.DESCRIPTION
  对齐 WP `check_comment()` / `wp_check_comment_data()` 的豁免匹配口径（Issue #7）：
    1. 邮箱命中注册用户：按 `user_id` 查已批准评论豁免，不要求 author 一致；
    2. 邮箱未命中注册用户：按 `author + email` 组合匹配，author 同 email 不同不豁免；
    3. 邮箱为空：WP 要求 author 与 email 均非空才进入豁免分支，故即便 author 单列有历史也待审；
    4. 豁免开关关闭（`comment_previously_approved=0`）：无历史的新访客直接通过；
    5. 手动审核开启（`comment_moderation=1`）时豁免失效：有历史也待审；
    6. 清理：删除临时评论，回退站点选项与文章评论计数，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentExemptionAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$OpenSlug = "hello-wordpress-rust",
    [string]$AdminLogin = "admin"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdCommentIds = @()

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

function Submit-Comment([string]$author, [string]$email, [string]$content) {
    $body = "author=" + [uri]::EscapeDataString($author) +
        "&email=" + [uri]::EscapeDataString($email) +
        "&content=" + [uri]::EscapeDataString($content)
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/posts/$OpenSlug/comments" `
            -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0
        return @{ Code = $resp.StatusCode; Location = [string]$resp.Headers.Location }
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $location = ""
        try {
            $location = [string]($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1)
        } catch { }
        return @{ Code = $code; Location = $location }
    }
}

function Insert-HistoryComment([string]$author, [string]$email, [int64]$userId) {
    $content = "exemption history $author"
    $sql = "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, comment_agent, comment_date, comment_date_gmt, comment_content, comment_approved, comment_type, comment_parent, user_id) VALUES ($openPostId, '$author', '$email', '', '203.0.113.20', 'wp-rust-regression/1.0', NOW(), NOW(), '$content', '1', 'comment', 0, $userId);"
    Invoke-MysqlSql $sql | Out-Null
    $id = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$author' ORDER BY comment_ID DESC LIMIT 1;"
    $script:createdCommentIds += $id
    return $id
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
$originalModeration = Get-Option "comment_moderation"
$originalPreviouslyApproved = Get-Option "comment_previously_approved"
$originalKeys = Get-Option "moderation_keys"
Write-Host "基线：评论 $baselineComments 条，文章 $openPostId 计数 $baselineCount"

# 场景标记（ASCII，避免 stdin 编码导致按名清理失效）
$guestAuthor = "reg-exempt-guest"
$guestEmail = "reg-exempt-guest@example.test"
$guestEmailOther = "reg-exempt-guest-other@example.test"
$memberAuthor = "reg-exempt-member"
$plainAuthor = "reg-exempt-plain"
$freshAuthor = "reg-exempt-fresh"
$freshEmail = "reg-exempt-fresh@example.test"
$offAuthor = "reg-exempt-off"
$offEmail = "reg-exempt-off@example.test"

try {
    # 3. 前置：关闭全局审核、开启历史豁免、清空关键词
    Set-Option "comment_moderation" "0"
    Set-Option "comment_previously_approved" "1"
    Set-Option "moderation_keys" ""

    # 4. 场景 A：author+email 组合命中历史豁免。
    # 说明：组合不匹配（author 同 email 不同、email 同 author 不同）的负向判定在 repo 层
    # sqlite 临时库单测覆盖（comment_history_guest_matches_author_and_email_pair）；
    # 现有决策纯函数在 comment_moderation=0 时兜底通过，HTTP 层不具备观测待审负例的条件。
    [void](Insert-HistoryComment $guestAuthor $guestEmail 0)

    $hit = Submit-Comment $guestAuthor $guestEmail "same author same email"
    $hitId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$guestAuthor' AND comment_author_email='$guestEmail' ORDER BY comment_ID DESC LIMIT 1;"
    if ($hitId -gt 0) { $createdCommentIds += $hitId }
    $hitApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$hitId AND comment_approved='1';"
    Assert-True ($hitApproved -eq 1) "组合一致（同 author+email）历史评论落库为已批准（id=$hitId）"
    Assert-True (-not $hit.Location.Contains("comment=awaiting")) "组合一致回跳不带 awaiting（Location=$($hit.Location)）"

    # 5. 场景 B：注册用户 email 命中按 user_id 豁免（author 可不同）
    $adminId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$AdminLogin' LIMIT 1;"
    $adminEmail = Get-TextScalar "SELECT user_email FROM ${TablePrefix}users WHERE user_login='$AdminLogin' LIMIT 1;"
    if ($adminId -gt 0 -and -not [string]::IsNullOrWhiteSpace($adminEmail)) {
        [void](Insert-HistoryComment "reg-exempt-admin-history" $adminEmail $adminId)
        $member = Submit-Comment $memberAuthor $adminEmail "registered email different author"
        $memberId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$memberAuthor' ORDER BY comment_ID DESC LIMIT 1;"
        if ($memberId -gt 0) { $createdCommentIds += $memberId }
        $memberApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$memberId AND comment_approved='1';"
        Assert-True ($memberApproved -eq 1) "注册用户按 user_id 豁免（email 命中、author 不同，id=$memberId）"
        Assert-True (-not $member.Location.Contains("comment=awaiting")) "注册用户豁免回跳不带 awaiting（Location=$($member.Location)）"
    } else {
        Write-Host "[SKIP] 未取到注册用户 $AdminLogin（id=$adminId，email='$adminEmail'），跳过 user_id 豁免场景" -ForegroundColor Yellow
    }

    # 6. 场景 C：email 为空时即便 author 单列有历史也待审
    # WP `check_comment()` 要求 `'' !== $author && '' !== $email` 才进入豁免分支，缺邮箱直接返回 false；
    # repo 层的 author 单列回退查询仍在，但判定不再因它放行。
    [void](Insert-HistoryComment $plainAuthor "" 0)
    $plain = Submit-Comment $plainAuthor "" "empty email fallback by author"
    $plainId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$plainAuthor' AND comment_author_email='' ORDER BY comment_ID DESC LIMIT 1;"
    if ($plainId -gt 0) { $createdCommentIds += $plainId }
    $plainApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$plainId AND comment_approved='1';"
    Assert-True ($plainApproved -eq 0) "email 为空时 author 历史不放行，评论入待审（id=$plainId）"
    Assert-True ($plain.Location.Contains("comment=awaiting")) "email 为空时回跳携带 awaiting（Location=$($plain.Location)）"

    # 7. 场景 D：豁免开启 + 无已批准历史的新访客 → 待审（WP 默认口径）
    $fresh = Submit-Comment $freshAuthor $freshEmail "fresh visitor without history"
    $freshId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$freshAuthor' ORDER BY comment_ID DESC LIMIT 1;"
    if ($freshId -gt 0) { $createdCommentIds += $freshId }
    $freshApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$freshId AND comment_approved='1';"
    Assert-True ($freshApproved -eq 0) "无历史新访客在豁免开启时入待审（id=$freshId）"
    Assert-True ($fresh.Location.Contains("comment=awaiting")) "无历史新访客回跳携带 awaiting（Location=$($fresh.Location)）"

    # 8. 场景 E：关闭豁免后同一新访客直接通过
    Set-Option "comment_previously_approved" "0"
    $off = Submit-Comment $offAuthor $offEmail "fresh visitor with exemption off"
    $offId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$offAuthor' ORDER BY comment_ID DESC LIMIT 1;"
    if ($offId -gt 0) { $createdCommentIds += $offId }
    $offApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$offId AND comment_approved='1';"
    Assert-True ($offApproved -eq 1) "豁免关闭后无历史新访客直接通过（id=$offId）"
    Assert-True (-not $off.Location.Contains("comment=awaiting")) "豁免关闭后回跳不带 awaiting（Location=$($off.Location)）"
    Set-Option "comment_previously_approved" "1"

    # 9. 场景 F：手动审核开启时豁免失效（有历史也待审）
    Set-Option "comment_moderation" "1"
    $moderated = Submit-Comment $guestAuthor $guestEmail "history exemption under manual moderation"
    $moderatedId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$guestAuthor' AND comment_content='history exemption under manual moderation' ORDER BY comment_ID DESC LIMIT 1;"
    if ($moderatedId -gt 0) { $createdCommentIds += $moderatedId }
    $moderatedApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$moderatedId AND comment_approved='1';"
    Assert-True ($moderatedApproved -eq 0) "手动审核开启时已批准历史不放行，评论入待审（id=$moderatedId）"
    Assert-True ($moderated.Location.Contains("comment=awaiting")) "手动审核开启时回跳携带 awaiting（Location=$($moderated.Location)）"
    Set-Option "comment_moderation" "0"
} finally {
    # 7. 清理：按 ID 删除临时评论，兜底按作者/邮箱标记删除，回退选项与文章计数
    foreach ($id in $createdCommentIds) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$id;" | Out-Null
        }
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author IN ('$guestAuthor', '$memberAuthor', '$plainAuthor', '$freshAuthor', '$offAuthor', 'reg-exempt-admin-history');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author_email IN ('$guestEmail', '$guestEmailOther', '$freshEmail', '$offEmail');" | Out-Null
    Restore-Option "comment_moderation" $originalModeration
    Restore-Option "comment_previously_approved" $originalPreviouslyApproved
    Restore-Option "moderation_keys" $originalKeys
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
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
