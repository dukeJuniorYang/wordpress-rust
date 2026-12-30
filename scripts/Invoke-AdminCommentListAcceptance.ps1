<#
.SYNOPSIS
  真实 MySQL 库上的后台评论列表、分页字段与审核状态过滤回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：后台评论 API 返回 401，后台页面 303 跳登录页；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 全部列表：GET /admin/api/comments 返回 total / page / per_page / total_pages，items 带文章标题；
    4. 已审过滤：?status=approved 只返回 comment_approved='1'，计数与 SQL 基线一致；
    5. 待审过滤：?status=pending 只返回 comment_approved='0'，计数与 SQL 基线一致；
    6. 后台页面：/admin/comments 渲染状态下拉与徽标，待审页面不混入已审评论作者；
    7. 清理：仅回退 user_pass 占位符；本脚本只读评论，不写入任何评论记录。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时凭据回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminCommentListAcceptance.ps1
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

# 2. 未登录拦截
try {
    $anon = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/comments"
    Assert-True $false "未登录访问 /admin/api/comments 应返回 401，实际 $($anon.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问后台评论 API 返回 401（实际 $code）"
}

try {
    $anonPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments" -MaximumRedirection 0
    Assert-True $false "未登录访问 /admin/comments 应跳转，实际 $($anonPage.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303 -and $location -eq "/admin/login") "未登录访问后台评论页 303 跳 /admin/login（实际 $code -> $location）"
}

# 3. SQL 基线：全部 / 已审 / 待审评论计数（仅 comment 类型）
$baselineAll = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment';"
$baselineApproved = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='1';"
$baselinePending = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='0';"
Assert-True ($baselineApproved + $baselinePending -eq $baselineAll) "SQL 基线：已审 + 待审 = 全部（$baselineApproved + $baselinePending = $baselineAll）"
Write-Host "基线：全部 $baselineAll，已审 $baselineApproved，待审 $baselinePending"

# 取一条已审评论作者，用于待审页面隔离断言（若存在）
$approvedAuthorLine = Invoke-MysqlSql "SELECT comment_author FROM ${TablePrefix}comments WHERE comment_type='comment' AND comment_approved='1' ORDER BY comment_ID LIMIT 1;"
$approvedAuthor = if ($approvedAuthorLine) { ($approvedAuthorLine | Select-Object -Last 1).Trim() } else { "" }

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
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 6. 全部列表：分页字段与计数一致，items 带文章标题
    $all = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($all.total -eq $baselineAll) "全部列表 total 与 SQL 基线一致（$($all.total) / $baselineAll）"
    Assert-True ($all.count -eq $baselineAll) "全部列表 count 与 total 一致（$($all.count)）"
    Assert-True ($all.page -eq 1) "全部列表 page=1（实际 $($all.page)）"
    Assert-True ($all.per_page -eq 10) "全部列表 per_page=10（实际 $($all.per_page)）"
    Assert-True ($all.total_pages -ge 1) "全部列表 total_pages>=1（实际 $($all.total_pages)）"
    $missingTitle = @($all.items | Where-Object { [string]::IsNullOrEmpty($_.post_title) })
    Assert-True ($missingTitle.Count -eq 0) "全部列表每条均带出所属文章标题"

    # 7. 已审过滤
    $approved = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=approved" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($approved.total -eq $baselineApproved) "已审过滤 total 与 SQL 基线一致（$($approved.total) / $baselineApproved）"
    $approvedBad = @($approved.items | Where-Object { $_.approved -ne "1" })
    Assert-True ($approvedBad.Count -eq 0) "已审过滤结果均为已审状态"

    # 8. 待审过滤
    $pending = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=pending" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($pending.total -eq $baselinePending) "待审过滤 total 与 SQL 基线一致（$($pending.total) / $baselinePending）"
    $pendingBad = @($pending.items | Where-Object { $_.approved -ne "0" })
    Assert-True ($pendingBad.Count -eq 0) "待审过滤结果均为待审状态"

    # 9. 后台页面渲染
    $page = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($page.StatusCode -eq 200) "后台评论页面 200"
    Assert-True ($page.Content -match 'name="status"') "后台评论页面含状态筛选下拉"

    if ($baselinePending -gt 0) {
        $pendingPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments?status=pending" -Headers @{ Cookie = $sessionCookie }
        Assert-True ($pendingPage.StatusCode -eq 200) "待审过滤页面 200"
        if (-not [string]::IsNullOrEmpty($approvedAuthor)) {
            Assert-True (-not ($pendingPage.Content -match [regex]::Escape($approvedAuthor))) "待审页面不混入已审评论作者（$approvedAuthor）"
        }
    }
} finally {
    # 10. 回退 user_pass；本脚本不写入评论，无需清理评论记录。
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
