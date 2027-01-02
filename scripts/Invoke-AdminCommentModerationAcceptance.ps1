<#
.SYNOPSIS
  真实 MySQL 库上的后台评论批准/驳回操作与计数联动回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：后台审核 API 返回 401；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 批准待审评论：POST /admin/api/comments/{id}/approve → 200，评论转已审，所属文章 comment_count +1，
       已审列表可检索、待审列表不再出现；
    4. 驳回已审评论：POST /admin/api/comments/{id}/unapprove → 200，评论转回待审，文章计数 -1，
       待审列表可检索、已审列表不再出现；
    5. 不存在评论审核返回 404；
    6. 清理：finally 回退该评论状态与文章计数到基线，并回退 user_pass。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminCommentModerationAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$targetCommentId = 0
$targetPostId = 0
$baselinePostCount = 0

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

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录拦截
try {
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/1/approve"
    Assert-True $false "未登录批准评论应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录审核评论 API 返回 401（实际 $code）"
}

# 3. 定位一条待审评论作为审核对象，并记录所属文章计数基线
$targetCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='0' ORDER BY comment_ID LIMIT 1;"
Assert-True ($targetCommentId -gt 0) "基线存在一条待审评论可供审核（id=$targetCommentId）"
if ($targetCommentId -gt 0) {
    $targetPostId = Get-Scalar "SELECT comment_post_ID FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId;"
    $baselinePostCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
    Write-Host "审核对象：评论 $targetCommentId，文章 $targetPostId，基线计数 $baselinePostCount"
}

# 4. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    if ($targetCommentId -gt 0) {
        # 6. 批准待审评论
        $approve = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$targetCommentId/approve" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($approve.status -eq "approved") "批准接口返回 status=approved（实际 $($approve.status)）"

        $approvedFlag = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId AND comment_approved='1';"
        Assert-True ($approvedFlag -eq 1) "批准后评论落库为已审"
        $countAfterApprove = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
        Assert-True ($countAfterApprove -eq $baselinePostCount + 1) "批准后文章计数 +1（基线 $baselinePostCount，当前 $countAfterApprove）"

        $approvedList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=approved" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inApproved = @($approvedList.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inApproved.Count -eq 1) "已审列表可检索到该评论"
        $pendingList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=pending" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inPending = @($pendingList.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inPending.Count -eq 0) "待审列表不再出现该评论"

        # 7. 驳回已审评论，回退到待审
        $unapprove = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$targetCommentId/unapprove" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($unapprove.status -eq "unapproved") "驳回接口返回 status=unapproved（实际 $($unapprove.status)）"

        $pendingFlag = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId AND comment_approved='0';"
        Assert-True ($pendingFlag -eq 1) "驳回后评论落库为待审"
        $countAfterUnapprove = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
        Assert-True ($countAfterUnapprove -eq $baselinePostCount) "驳回后文章计数回退基线（基线 $baselinePostCount，当前 $countAfterUnapprove）"

        $pendingList2 = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=pending" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inPending2 = @($pendingList2.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inPending2.Count -eq 1) "待审列表重新检索到该评论"
        $approvedList2 = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=approved" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inApproved2 = @($approvedList2.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inApproved2.Count -eq 0) "已审列表不再出现该评论"

        # 7.1 移入垃圾箱（D-4）：待审 → trash，计数不变（待审本就不计数）
        $trashResp = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$targetCommentId/trash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($trashResp.status -eq "trashed") "移入垃圾箱返回 status=trashed（实际 $($trashResp.status)）"
        $trashFlag = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId AND comment_approved='trash';"
        Assert-True ($trashFlag -eq 1) "移入垃圾箱后落库为 trash"

        $trashList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=trash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inTrash = @($trashList.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inTrash.Count -eq 1) "垃圾箱列表可检索到该评论"
        $pendingList3 = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=pending" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        $inPending3 = @($pendingList3.items | Where-Object { $_.id -eq $targetCommentId })
        Assert-True ($inPending3.Count -eq 0) "移入垃圾箱后待审列表不再出现"
        $countInTrash = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
        Assert-True ($countInTrash -eq $baselinePostCount) "待审移入垃圾箱不改文章计数（$countInTrash）"

        $trashPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments?status=trash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($trashPage.StatusCode -eq 200) "后台评论垃圾箱页返回 200"
        Assert-True ($trashPage.Content.Contains("/admin/api/comments/$targetCommentId/untrash")) "垃圾箱行内提供还原入口"

        # 7.2 还原：trash → 待审，计数仍不变
        $untrashResp = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$targetCommentId/untrash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($untrashResp.status -eq "pending") "还原返回 status=pending（实际 $($untrashResp.status)）"
        $restoredInner = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId AND comment_approved='0';"
        Assert-True ($restoredInner -eq 1) "还原后落库为待审"
        $countAfterUntrash = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
        Assert-True ($countAfterUntrash -eq $baselinePostCount) "还原后文章计数不变（$countAfterUntrash）"
    }

    # 8. 不存在评论审核返回 404
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/999999/approve" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
        Assert-True $false "不存在评论批准应返回 404"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "不存在评论审核返回 404（实际 $code）"
    }
} finally {
    # 9. 兜底回退：评论状态与文章计数恢复基线，回退 user_pass。
    if ($targetCommentId -gt 0) {
        Invoke-MysqlSql "UPDATE ${TablePrefix}comments SET comment_approved='0' WHERE comment_ID=$targetCommentId;" | Out-Null
        Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselinePostCount WHERE ID=$targetPostId;" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 10. 基线回退核验
if ($targetCommentId -gt 0) {
    $restoredFlag = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$targetCommentId AND comment_approved='0';"
    Assert-True ($restoredFlag -eq 1) "结束后评论回退为待审基线"
    $restoredCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$targetPostId;"
    Assert-True ($restoredCount -eq $baselinePostCount) "结束后文章计数回退基线（$baselinePostCount）"
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
