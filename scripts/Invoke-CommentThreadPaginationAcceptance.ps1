<#
.SYNOPSIS
  真实 MySQL 库上的 F6 评论嵌套、前台分页字段与 spam/trash 状态读取回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 健康检查；未登录后台拦截；预置口令登录拿会话 Cookie；
    2. 直接落库临时评论：一条已审回复（comment_parent 指向既有已审评论）、一条垃圾(spam)、一条回收站(trash)；
    3. 前台详情 API：返回 comment_page / comment_total_pages，已审回复出现，spam/trash 不进入前台；
    4. 后台 API：status=spam / status=trash 分别只命中对应临时评论；approved / pending 基线不回归；
    5. 后台页面：渲染 spam/trash 筛选项与对应徽标；
    6. 清理：删除全部临时评论，回退 user_pass 占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；临时数据作者/内容均用 ASCII，规避 docker exec 中文编码问题。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentThreadPaginationAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$PostSlug = "hello-wordpress-rust"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$tempIds = New-Object System.Collections.Generic.List[int64]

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

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录后台拦截
try {
    $anon = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/comments"
    Assert-True $false "未登录访问后台评论 API 应返回 401，实际 $($anon.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问后台评论 API 返回 401（实际 $code）"
}

# 3. SQL 基线：已审 / 待审 / 垃圾 / 回收站计数
$baselineApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='1';"
$baselinePending = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='0';"
$baselineSpam = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='spam';"
$baselineTrash = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='trash';"
Write-Host "基线：已审 $baselineApproved，待审 $baselinePending，垃圾 $baselineSpam，回收站 $baselineTrash"

# 取既有已审评论作为回复父评论
$parentLine = Invoke-MysqlSql "SELECT CAST(comment_ID AS SIGNED) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='1' ORDER BY comment_ID LIMIT 1;"
$parentId = if ($parentLine) {
    $v = ($parentLine | Select-Object -Last 1).Trim()
    if ($v -match '^\d+$') { [int64]$v } else { 0 }
} else { 0 }
Assert-True ($parentId -gt 0) "存在可作为回复父级的已审评论（ID=$parentId）"

# 4. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录并保存会话 Cookie
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 6. 落库临时评论：回复 / 垃圾 / 回收站
    $insertSql = @"
INSERT INTO ${TablePrefix}comments
  (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP,
   comment_date, comment_date_gmt, comment_content, comment_agent, comment_type, comment_approved, comment_parent, user_id)
VALUES
  (1, 'F6TempReply', '', '', '127.0.0.1', NOW(), NOW(), 'F6 temp reply body', 'f6-test', 'comment', '1', $parentId, 0),
  (1, 'F6TempSpam', '', '', '127.0.0.1', NOW(), NOW(), 'F6 temp spam body', 'f6-test', 'comment', 'spam', 0, 0),
  (1, 'F6TempTrash', '', '', '127.0.0.1', NOW(), NOW(), 'F6 temp trash body', 'f6-test', 'comment', 'trash', 0, 0);
"@
    Invoke-MysqlSql $insertSql | Out-Null

    $replyId = Get-Scalar "SELECT CAST(comment_ID AS SIGNED) FROM ${TablePrefix}comments WHERE comment_author='F6TempReply' ORDER BY comment_ID DESC LIMIT 1;"
    $spamId = Get-Scalar "SELECT CAST(comment_ID AS SIGNED) FROM ${TablePrefix}comments WHERE comment_author='F6TempSpam' ORDER BY comment_ID DESC LIMIT 1;"
    $trashId = Get-Scalar "SELECT CAST(comment_ID AS SIGNED) FROM ${TablePrefix}comments WHERE comment_author='F6TempTrash' ORDER BY comment_ID DESC LIMIT 1;"
    foreach ($id in @($replyId, $spamId, $trashId)) { if ($id -gt 0) { $tempIds.Add($id) } }
    Assert-True ($replyId -gt 0 -and $spamId -gt 0 -and $trashId -gt 0) "临时回复/垃圾/回收站评论均落库（$replyId / $spamId / $trashId）"

    # 7. 前台详情 API：分页字段存在；已审回复进入，spam/trash 排除
    $detail = Invoke-RestMethod -UseBasicParsing "$BaseUrl/api/posts/$PostSlug"
    Assert-True ($null -ne $detail.comment_page) "前台详情返回 comment_page 字段"
    Assert-True ($null -ne $detail.comment_total_pages) "前台详情返回 comment_total_pages 字段"
    $frontAuthors = @($detail.comments | ForEach-Object { $_.author })
    Assert-True ($frontAuthors -contains "F6TempReply") "前台已审回复进入评论列表"
    Assert-True (-not ($frontAuthors -contains "F6TempSpam")) "前台排除 spam 评论"
    Assert-True (-not ($frontAuthors -contains "F6TempTrash")) "前台排除 trash 评论"

    # 8. 后台 API：spam / trash 过滤隔离；approved / pending 基线不回归
    $spamList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=spam" -Headers @{ Cookie = $sessionCookie }
    $spamBad = @($spamList.items | Where-Object { $_.approved -ne "spam" })
    Assert-True ($spamBad.Count -eq 0) "spam 过滤结果均为 spam 状态"
    Assert-True ($spamList.total -eq ($baselineSpam + 1)) "spam 计数 = 基线 + 1（$($spamList.total) / $baselineSpam）"

    $trashList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=trash" -Headers @{ Cookie = $sessionCookie }
    $trashBad = @($trashList.items | Where-Object { $_.approved -ne "trash" })
    Assert-True ($trashBad.Count -eq 0) "trash 过滤结果均为 trash 状态"
    Assert-True ($trashList.total -eq ($baselineTrash + 1)) "trash 计数 = 基线 + 1（$($trashList.total) / $baselineTrash）"

    $approvedList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=approved" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($approvedList.total -eq ($baselineApproved + 1)) "approved 计数 = 基线 + 回复（$($approvedList.total) / $baselineApproved）"
    $pendingList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=pending" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($pendingList.total -eq $baselinePending) "pending 计数不回归（$($pendingList.total) / $baselinePending）"

    # 9. 后台页面：spam/trash 筛选项与徽标
    $adminPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments?status=spam" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($adminPage.StatusCode -eq 200) "后台 spam 过滤页面 200"
    Assert-True ($adminPage.Content -match 'value="spam"') "后台下拉含垃圾筛选项"
    Assert-True ($adminPage.Content -match 'value="trash"') "后台下拉含回收站筛选项"
    Assert-True ($adminPage.Content -match "F6TempSpam") "后台 spam 页面展示临时垃圾评论"

    # 10. 前台页面：回复作者在详情页 HTML 出现（嵌套组装后渲染）
    $frontPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/posts/$PostSlug"
    Assert-True ($frontPage.Content -match "F6TempReply") "前台详情页 HTML 渲染已审回复"
} finally {
    # 11. 清理临时评论并回退 user_pass
    if ($tempIds.Count -gt 0) {
        $idList = ($tempIds -join ",")
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID IN ($idList);" | Out-Null
    }
    $remain = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_author IN ('F6TempReply','F6TempSpam','F6TempTrash');"
    Assert-True ($remain -eq 0) "临时评论已全部清理（残留 $remain）"

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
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
