<#
.SYNOPSIS
  后台路由未登录越权拦截回归（只读，不落库、不写凭据、无需清理回退）。

.DESCRIPTION
  不带会话遍历全部后台页面与后台 GET API，核对鉴权中间件口径：
    - 后台页面：未登录 303 跳转 /admin/login；
    - 后台 API：未登录 401 JSON。
  脚本只做只读 HTTP 探测，不编译、不起服务、不写业务数据，也不改写用户口令。

  前置：服务已启动（默认 http://127.0.0.1:8080），健康检查通过。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminGuardAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080"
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

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
}

# 健康检查前置。
try {
    Invoke-WebRequest -Uri "$BaseUrl/health" -UseBasicParsing -TimeoutSec 5 | Out-Null
} catch {
    Write-Host "[FAIL] 服务未响应：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

# 后台页面：未登录应 303 跳 /admin/login。
$pages = @(
    "/admin",
    "/admin/posts",
    "/admin/posts/new",
    "/admin/posts/1/edit",
    "/admin/terms",
    "/admin/terms/new",
    "/admin/terms/1/edit",
    "/admin/settings",
    "/admin/comments",
    "/admin/comments/1/edit",
    "/admin/media",
    "/admin/media/1/edit"
)

foreach ($path in $pages) {
    try {
        $resp = Invoke-WebRequest -Uri "$BaseUrl$path" -UseBasicParsing -MaximumRedirection 0 -ErrorAction Stop
        Assert-True $false "未登录访问后台页面 $path 应 303，实际 $($resp.StatusCode)"
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        $location = Get-ResponseHeader $_.Exception.Response "Location"
        Assert-True (
            $code -eq 303 -and $location -eq "/admin/login"
        ) "未登录后台页面 $path 303 跳 /admin/login（实际 $code -> $location）"
    }
}

# 后台 GET API：未登录应 401。
$apis = @(
    "/admin/api/posts",
    "/admin/api/terms",
    "/admin/api/settings",
    "/admin/api/comments",
    "/admin/api/media"
)

foreach ($path in $apis) {
    try {
        $resp = Invoke-WebRequest -Uri "$BaseUrl$path" -UseBasicParsing -MaximumRedirection 0 -ErrorAction Stop
        Assert-True $false "未登录访问后台 API $path 应 401，实际 $($resp.StatusCode)"
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        Assert-True ($code -eq 401) "未登录后台 API $path 返回 401（实际 $code）"
    }
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部后台越权拦截用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
