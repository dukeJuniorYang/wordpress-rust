<#
.SYNOPSIS
  真实库上的定时发布（future → publish）到点转换回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #11 触发内核的端到端行为：
    1. 健康检查后插入三行样本：已到期的 future 文章、未到期的 future 文章、已到期的 future 页面；
    2. 反复请求站点，等待请求级 tick（60 秒节流）把到期文章转成 publish；
    3. 断言：到期文章转 publish 且 `post_date` 保留原定时时刻、未到期文章仍为 future、页面不参与转换；
    4. finally 中按 post_name 删除样本，恢复基线。

  时钟基线说明：应用侧 `now_datetime_string()` 取 UTC 时钟（与文章写入同源），
  因此样本的 `post_date` 也按 UTC 生成，「已到期 / 未到期」以 UTC 计算，避免本机时区干扰。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库。

.EXAMPLE
  pwsh -File scripts/Invoke-FuturePublishAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [int]$WaitSeconds = 90
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]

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

# 读单行 `状态 \t 定时时刻`；行不存在时返回空字符串。
function Get-PostState([string]$slug) {
    $line = Invoke-MysqlSql "SELECT post_status, CAST(post_date AS CHAR) FROM ${TablePrefix}posts WHERE post_name='$slug';" | Select-Object -Last 1
    if ([string]::IsNullOrWhiteSpace($line)) { return $null }
    $parts = $line.Split("`t")
    return [pscustomobject]@{ Status = $parts[0].Trim(); Date = $parts[1].Trim() }
}

function New-SampleRow([string]$slug, [string]$title, [string]$status, [string]$postType, [string]$date) {
    $values = @(
        "1",                          # post_author
        "'$date'",                    # post_date
        "'$date'",                    # post_date_gmt
        "'<p>定时发布回归样本。</p>'", # post_content
        "'$title'",                   # post_title
        "''",                         # post_excerpt
        "'$status'",                  # post_status
        "'open'",                     # comment_status
        "'open'",                     # ping_status
        "'$slug'",                    # post_name
        "''",                         # to_ping
        "''",                         # pinged
        "'$date'",                    # post_modified
        "'$date'",                    # post_modified_gmt
        "''",                         # post_content_filtered
        "0",                          # post_parent
        "'http://localhost:8080/?p=0'",
        "0",                          # menu_order
        "'$postType'",                # post_type
        "''",                         # post_mime_type
        "0"                           # comment_count
    ) -join ", "
    Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES ($values);
"@ | Out-Null
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

$suffix = [DateTime]::UtcNow.ToString("yyyyMMddHHmmss")
$dueSlug = "future-due-$suffix"
$laterSlug = "future-later-$suffix"
$pageSlug = "future-page-$suffix"

$nowUtc = [DateTime]::UtcNow
$dueDate = $nowUtc.AddDays(-1).ToString("yyyy-MM-dd HH:mm:ss")
$laterDate = $nowUtc.AddDays(2).ToString("yyyy-MM-dd HH:mm:ss")

try {
    New-SampleRow -slug $dueSlug -title "到点的定时文章" -status "future" -postType "post" -date $dueDate
    New-SampleRow -slug $laterSlug -title "未到点的定时文章" -status "future" -postType "post" -date $laterDate
    New-SampleRow -slug $pageSlug -title "到点的定时页面" -status "future" -postType "page" -date $dueDate

    $due = Get-PostState $dueSlug
    Assert-True ($null -ne $due -and $due.Status -eq "future") "样本插入成功：到期文章初始为 future"

    # 2. 反复请求触发请求级 tick（60 秒节流），最多等 WaitSeconds 秒。
    $deadline = (Get-Date).AddSeconds($WaitSeconds)
    $converted = $false
    while ((Get-Date) -lt $deadline) {
        try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/health" | Out-Null } catch { }
        $due = Get-PostState $dueSlug
        if ($null -ne $due -and $due.Status -eq "publish") { $converted = $true; break }
        Start-Sleep -Seconds 3
    }

    # 3. 断言
    Assert-True $converted "到期文章在 $WaitSeconds 秒内被 tick 转为 publish"

    $due = Get-PostState $dueSlug
    if ($converted) {
        Assert-True ($due.Status -eq "publish") "到期文章状态为 publish"
        Assert-True ($due.Date -eq $dueDate) "到期文章保留原定时时刻（$dueDate）"
    }

    $later = Get-PostState $laterSlug
    Assert-True ($later.Status -eq "future") "未到期文章仍为 future"

    $page = Get-PostState $pageSlug
    Assert-True ($page.Status -eq "future") "页面不参与自动发布，仍为 future"

    try {
        $list = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
        Assert-True ($list.StatusCode -eq 200) "转换后文章列表 /api/posts 仍返回 200"
    } catch {
        Assert-True $false "转换后文章列表 /api/posts 请求失败：$($_.Exception.Message)"
    }
} finally {
    # 4. 清理样本
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name IN ('$dueSlug','$laterSlug','$pageSlug');" | Out-Null
    $remaining = Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name IN ('$dueSlug','$laterSlug','$pageSlug');" | Select-Object -Last 1
    Assert-True ([string]$remaining.Trim() -eq "0") "回归样本已清理"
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
