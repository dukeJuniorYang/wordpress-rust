<#
.SYNOPSIS
  真实库上的「搜索引擎可见性 + 安全响应头」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 `blog_public` 真正生效的两条通路（docs/17 G-02 / G-07）：
    1. `blog_public = 1`：`/robots.txt` 只挡后台、前台 HTML 不带 `noindex`；
    2. `blog_public = 0`：`/robots.txt` 整站 `Disallow: /`、前台 HTML 注入
       `<meta name="robots" content="noindex, nofollow">`、JSON 接口不受影响；
    3. 所有响应都带 `X-Content-Type-Options` / `X-Frame-Options` / `Referrer-Policy`。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-SearchEngineVisibilityAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$script:originalPublic = $null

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

# 两种响应对象要分别处理：Invoke-WebRequest 成功返回的 Headers 是字典（无 GetValues），
# 异常路径上的 HttpResponseMessage.Headers 才有 GetValues。
function Get-ResponseHeader($response, [string]$name) {
    if ($null -eq $response) { return $null }
    try {
        foreach ($key in $response.Headers.Keys) {
            if ([string]::Equals($key, $name, [System.StringComparison]::OrdinalIgnoreCase)) {
                $value = $response.Headers[$key]
                if ($value -is [array]) { return ($value | Select-Object -First 1) }
                return [string]$value
            }
        }
    } catch { }
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch { }
    return $null
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

$script:originalPublic = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='blog_public' LIMIT 1;" | Select-Object -Last 1)".Trim()
if ([string]::IsNullOrWhiteSpace($script:originalPublic)) { $script:originalPublic = "1" }

try {
    # ---------- 1. 允许收录 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='1' WHERE option_name='blog_public';" | Out-Null
    $robotsOpen = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/robots.txt"
    Assert-True ($robotsOpen.StatusCode -eq 200) "blog_public=1 时 /robots.txt 返回 200"
    Assert-True ($robotsOpen.Content.Contains("User-agent: *")) "/robots.txt 含 User-agent: *"
    Assert-True ($robotsOpen.Content.Contains("Disallow: /admin")) "允许收录时只挡后台（Disallow: /admin）"
    Assert-True (-not $robotsOpen.Content.Contains("Disallow: /`n")) "允许收录时不整站屏蔽"
    # sitemap 指针的 host 来自库中 home 选项（可能与脚本用的 BaseUrl 主机名不同），
    # 因此断言「形态正确 + 指针所指地址真的能取到 sitemap」，不强绑 BaseUrl。
    $sitemapLine = ($robotsOpen.Content -split "`n" | Where-Object { $_ -match '^\s*Sitemap:' } | Select-Object -First 1)
    Assert-True ($null -ne $sitemapLine) "允许收录时 /robots.txt 给出 Sitemap 指针"
    $sitemapUrl = ""
    if ($sitemapLine) { $sitemapUrl = ($sitemapLine -replace '^\s*Sitemap:\s*', '').Trim() }
    Assert-True ($sitemapUrl -match '^https?://[^/\s]+(:[0-9]+)?/sitemap\.xml$') "Sitemap 指针形态正确（$sitemapUrl）"
    if ($sitemapUrl) {
        $sitemapStatus = 0
        try {
            $smResp = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 $sitemapUrl
            $sitemapStatus = [int]$smResp.StatusCode
        } catch { $sitemapStatus = 0 }
        Assert-True ($sitemapStatus -eq 200) "robots 指针所指 sitemap 可访问（实际 $sitemapStatus）"
    }

    $frontOpen = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/"
    Assert-True (-not $frontOpen.Content.Contains("noindex")) "允许收录时前台 HTML 不带 noindex"

    # ---------- 2. 关闭收录 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='0' WHERE option_name='blog_public';" | Out-Null
    $robotsClosed = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/robots.txt"
    Assert-True ($robotsClosed.Content.Contains("Disallow: /")) "关闭收录时 /robots.txt 整站屏蔽（Disallow: /）"
    Assert-True (-not $robotsClosed.Content.Contains("Sitemap:")) "关闭收录时 /robots.txt 不给 sitemap 指针"

    $frontClosed = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/"
    Assert-True ($frontClosed.StatusCode -eq 200) "关闭收录后前台页面仍可访问（200）"
    Assert-True ($frontClosed.Content.Contains('<meta name="robots" content="noindex, nofollow">')) "关闭收录时前台 HTML 注入 noindex, nofollow"
    Assert-True ($frontClosed.Content.Contains("<h1>")) "注入 noindex 后页面结构保持完整"

    $detailClosed = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
    Assert-True ($detailClosed.StatusCode -eq 200) "JSON 接口在关闭收录时仍返回 200"
    Assert-True (-not $detailClosed.Content.Contains("noindex")) "JSON 响应不注入 robots meta"

    $missingClosed = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/not-exist-page-xyz" | Out-Null
        $missingClosed = 200
    } catch {
        $missingClosed = $_.Exception.Response.StatusCode.value__
    }
    Assert-True ($missingClosed -eq 404) "关闭收录时 404 行为不变（$missingClosed）"

    # ---------- 3. 安全响应头 ----------
    $probe = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/"
    Assert-True ((Get-ResponseHeader $probe "X-Content-Type-Options") -eq "nosniff") "响应头含 X-Content-Type-Options: nosniff"
    Assert-True ((Get-ResponseHeader $probe "X-Frame-Options") -eq "SAMEORIGIN") "响应头含 X-Frame-Options: SAMEORIGIN"
    Assert-True ((Get-ResponseHeader $probe "Referrer-Policy") -eq "strict-origin-when-cross-origin") "响应头含 Referrer-Policy: strict-origin-when-cross-origin"
    $apiProbe = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
    Assert-True ((Get-ResponseHeader $apiProbe "X-Content-Type-Options") -eq "nosniff") "JSON 接口同样带安全响应头"
} finally {
    if ($null -ne $script:originalPublic -and $script:originalPublic -ne "") {
        $restore = $script:originalPublic.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restore' WHERE option_name='blog_public';" | Out-Null
    }
    $restored = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='blog_public' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Assert-True ($restored -eq $script:originalPublic.Trim()) "blog_public 已恢复原值（$restored）"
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
