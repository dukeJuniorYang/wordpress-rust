<#
.SYNOPSIS
  真实库上的后台「定时发布」入口回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #11 后台入口（站点本地时间录入 → 入库换算 UTC → 到期判定）：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退原值）；
    2. 新建 `status=future` + 本地未来时刻 → 库内 `post_status=future`，`post_date` /
       `post_date_gmt` 均为按站点 `gmt_offset` 换算后的 UTC 值；
    3. 新建 `status=future` + 本地已过去时刻 → 直接落为 `publish`，发布日期保留填写值；
    4. 新建 `status=future` 但不填时刻 → 400；
    5. 编辑页 `/admin/posts/{id}/edit` 的「定时」选项与本地时间回显；
    6. 更新改期 → 库内发布日期按新时刻重排；
    7. 前台列表 `/api/posts` 不含未到期的定时文章；
    8. finally 删除临时文章，user_pass 回退。

  时钟基线：录入为站点本地时间（UTC + 站点 `gmt_offset`），入库为 UTC；
  脚本按同一偏移构造期望值，避免本机时区干扰。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库。

.EXAMPLE
  pwsh -File scripts/Invoke-ScheduledPublishAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$MarkerSlug = "acceptance-scheduled-publish",
    [string]$PastSlug = "acceptance-scheduled-past",
    [string]$BareSlug = "acceptance-scheduled-bare"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$originalHash = $null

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

function Get-PostRow([string]$slug) {
    # 修订快照与主文章共用 post_name，这里只取主文章（post_type='post'）最新一行。
    $line = Invoke-MysqlSql "SELECT post_status, CAST(post_date AS CHAR), CAST(post_date_gmt AS CHAR) FROM ${TablePrefix}posts WHERE post_name='$slug' AND post_type='post' ORDER BY ID DESC LIMIT 1;" | Select-Object -Last 1
    if ([string]::IsNullOrWhiteSpace($line)) { return $null }
    $parts = $line.Split("`t")
    return [pscustomobject]@{
        Status  = $parts[0].Trim()
        Date    = $parts[1].Trim()
        DateGmt = $parts[2].Trim()
    }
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
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

# 站点本地时间字符串（UTC + 偏移）与对应的 UTC 入库字符串。
function Format-Scheduled([DateTime]$utc, [int]$offsetMinutes, [string]$separator) {
    $local = $utc.AddMinutes($offsetMinutes)
    $format = "yyyy-MM-dd" + $separator + "HH:mm:ss"
    return $local.ToString($format)
}

function New-PostPayload([string]$title, [string]$slug, [string]$status, $scheduledAt) {
    $payload = [ordered]@{
        title          = $title
        content        = "<p>后台定时发布回归样本。</p>"
        excerpt        = ""
        slug           = $slug
        status         = $status
        post_type      = "post"
        author_id      = 1
        comment_status = "open"
        terms          = @()
    }
    if ($null -ne $scheduledAt) { $payload["scheduled_at"] = $scheduledAt }
    return $payload
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 站点时区偏移（分钟）：与页面回显、入库换算同源。
$offsetHours = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='gmt_offset' LIMIT 1;" | Select-Object -Last 1)
if ([string]::IsNullOrWhiteSpace($offsetHours)) { $offsetHours = "0" }
$offsetMinutes = [int][math]::Round(([double]$offsetHours) * 60)
Assert-True ($true) "站点时区偏移读取为 ${offsetMinutes} 分钟（gmt_offset=$offsetHours）"

$suffix = [DateTime]::UtcNow.ToString("yyyyMMddHHmmss")
$nowUtc = [DateTime]::UtcNow
$futureUtc = $nowUtc.AddDays(2)
$reschedUtc = $nowUtc.AddDays(3)
$pastUtc = $nowUtc.AddDays(-1)

$futureLocal = Format-Scheduled $futureUtc $offsetMinutes " "
$reschedLocal = Format-Scheduled $reschedUtc $offsetMinutes " "
$pastLocal = Format-Scheduled $pastUtc $offsetMinutes " "
# 编辑页的 datetime-local 回显精确到分钟。
$futureLocalInput = $futureUtc.AddMinutes($offsetMinutes).ToString("yyyy-MM-dd'T'HH:mm")

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 4. 登录
    try {
        $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 5. 新建未到期的定时文章：状态 future，发布日期换算为 UTC
    $futurePayload = New-PostPayload -title "后台排期文章 $suffix" -slug $MarkerSlug -status "future" -scheduledAt $futureLocal
    $created = Post-Json "/admin/api/posts/new" $futurePayload
    $futureId = [int64]$created.id
    Assert-True ($futureId -gt 0) "新建定时文章返回 ID（$futureId）"

    $row = Get-PostRow $MarkerSlug
    Assert-True ($null -ne $row -and $row.Status -eq "future") "未到期样本落库为 future"
    $expectedFuture = $futureUtc.ToString("yyyy-MM-dd HH:mm:ss")
    Assert-True ($row.Date -eq $expectedFuture) "发布日期按站点偏移换算成 UTC（$($row.Date)）"
    Assert-True ($row.DateGmt -eq $expectedFuture) "post_date_gmt 与 post_date 同为 UTC"

    # 6. 新建已过去的定时时刻：直接发布，日期保留填写值
    $pastPayload = New-PostPayload -title "后台过期排期 $suffix" -slug $PastSlug -status "future" -scheduledAt $pastLocal
    $pastCreated = Post-Json "/admin/api/posts/new" $pastPayload
    Assert-True ([int64]$pastCreated.id -gt 0) "新建过期排期返回 ID"
    $pastRow = Get-PostRow $PastSlug
    Assert-True ($pastRow.Status -eq "publish") "本地时刻已过去时直接落为 publish"
    Assert-True ($pastRow.Date -eq $pastUtc.ToString("yyyy-MM-dd HH:mm:ss")) "过期样本仍保留填写日期"

    # 7. 定时状态但不填时刻：400
    $barePayload = New-PostPayload -title "后台定时无时刻 $suffix" -slug $BareSlug -status "future" -scheduledAt $null
    $bareCode = 0
    try {
        Post-Json "/admin/api/posts/new" $barePayload | Out-Null
    } catch {
        $bareCode = $_.Exception.Response.StatusCode.value__
    }
    Assert-True ($bareCode -eq 400) "定时状态缺发布日期返回 400（实际 $bareCode）"

    # 8. 编辑页：定时选项 + 本地时间回显
    $edit = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts/$futureId/edit" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($edit.StatusCode -eq 200) "编辑页返回 200"
    Assert-True ($edit.Content.Contains('<option value="future" selected>')) "编辑页状态选中「定时」"
    Assert-True ($edit.Content.Contains('value="' + $futureLocalInput + '"')) "编辑页按站点本地时间回显定时时刻（$futureLocalInput）"

    # 9. 更新改期：发布日期按新时刻重排
    $updatePayload = New-PostPayload -title "后台排期文章 $suffix" -slug $MarkerSlug -status "future" -scheduledAt $reschedLocal
    Post-Json "/admin/api/posts/$futureId/edit" $updatePayload | Out-Null
    $rescheduled = Get-PostRow $MarkerSlug
    Assert-True ($rescheduled.Date -eq $reschedUtc.ToString("yyyy-MM-dd HH:mm:ss")) "改期后发布日期更新为新时刻"
    Assert-True ($rescheduled.Status -eq "future") "改期后仍为 future"

    # 10. 前台列表不暴露未到期的定时文章
    $list = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
    Assert-True ($list.StatusCode -eq 200) "前台文章列表返回 200"
    Assert-True (-not $list.Content.Contains($MarkerSlug)) "前台列表不含未到期的定时文章"
} finally {
    # 11. 清理样本并回退 user_pass
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$PastSlug','$BareSlug');" | Out-Null
    $remaining = Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$PastSlug','$BareSlug');" | Select-Object -Last 1
    Assert-True ([string]$remaining.Trim() -eq "0") "回归样本已清理"
    if ($null -ne $originalHash -and $originalHash -ne "") {
        $restore = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$restore' WHERE ID=1;" | Out-Null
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
