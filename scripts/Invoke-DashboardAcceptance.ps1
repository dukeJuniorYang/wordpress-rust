<#
.SYNOPSIS
  真实 MySQL 库上的后台仪表盘聚合页回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. GET /admin 返回 200 仪表盘 HTML；
    3. 页面四个计数卡片与真实库同源口径一致：
       文章（post_type='post'，全部状态）、页面（post_type='page'）、
       评论（comment_type='comment'，全部审核态）、媒体（post_type='attachment'）；
    4. 「最近文章 / 最近评论 / 最近媒体」分区标题出现在页面；
    5. 仪表盘只读不写，结束后核验文章 / 页面 / 评论 / 媒体数量回退基线，user_pass 回退占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-DashboardAcceptance.ps1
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

# 2. 基线采集：与仪表盘同源口径
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselinePages = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='page';"
$baselineComments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment';"
$baselineAttachments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment';"
Write-Host "基线：文章 $baselinePosts，页面 $baselinePages，评论 $baselineComments，媒体 $baselineAttachments"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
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

    # 5. 打开仪表盘
    $dashboard = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($dashboard.StatusCode -eq 200) "GET /admin 返回 200 仪表盘页面"
    $html = $dashboard.Content

    # 6. 四个计数卡片与库内同源计数一致（卡片数字渲染为 <div class="num">N</div>）
    $cardPattern = '<div class="num">(\d+)</div>'
    $cardMatches = [regex]::Matches($html, $cardPattern)
    $cardNumbers = @($cardMatches | ForEach-Object { [int64]$_.Groups[1].Value })
    Assert-True ($cardNumbers.Count -ge 4) "仪表盘渲染出至少 4 个计数卡片（实际 $($cardNumbers.Count)）"
    Assert-True ($cardNumbers -contains $baselinePosts) "文章计数卡片为 $baselinePosts（实际：$($cardNumbers -join ',')）"
    Assert-True ($cardNumbers -contains $baselinePages) "页面计数卡片为 $baselinePages（实际：$($cardNumbers -join ',')）"
    Assert-True ($cardNumbers -contains $baselineComments) "评论计数卡片为 $baselineComments（实际：$($cardNumbers -join ',')）"
    Assert-True ($cardNumbers -contains $baselineAttachments) "媒体计数卡片为 $baselineAttachments（实际：$($cardNumbers -join ',')）"

    # 7. 最近动态分区标题
    Assert-True ($html -match "最近文章") "页面含「最近文章」分区"
    Assert-True ($html -match "最近评论") "页面含「最近评论」分区"
    Assert-True ($html -match "最近媒体") "页面含「最近媒体」分区"
}
finally {
    # 8. 回退 user_pass 占位符（仪表盘只读，不产生临时业务数据）
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 9. 基线回退核验（仪表盘只读，数量不应变化）
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$pagesAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='page';"
$commentsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment';"
$attachmentsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($pagesAfter -eq $baselinePages) "页面数量回退基线（基线 $baselinePages，当前 $pagesAfter）"
Assert-True ($commentsAfter -eq $baselineComments) "评论数量回退基线（基线 $baselineComments，当前 $commentsAfter）"
Assert-True ($attachmentsAfter -eq $baselineAttachments) "媒体数量回退基线（基线 $baselineAttachments，当前 $attachmentsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
