<#
.SYNOPSIS
  真实 MySQL 库上的登录会话与「记住我」Cookie 口径回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #16 会话增强：登录页表单、会话 Cookie 寿命与退出清空。
    1. GET /admin/login 返回 200，表单含「记住我」复选框；
    2. 未勾选记住我登录：303 回后台，Set-Cookie 为浏览器会话 Cookie（无 Max-Age）；
    3. 勾选记住我登录：303 回后台，Set-Cookie 含 Max-Age=1209600（14 天，对齐 WP 默认）；
    4. 退出登录：Set-Cookie Max-Age=0 立即清空会话 Cookie；
    5. 清理：finally 回退管理员口令哈希。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AuthSessionAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$FixturePassword = "",
    [string]$TestBcryptHash = ""
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$originalAdminHash = $null
$REMEMBER_MAX_AGE = 1209600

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

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
}

# 提交登录表单；返回 @{ Status; Cookie }，303 时 Cookie 为 Set-Cookie 原始值。
function Submit-Login([hashtable]$fields) {
    $parts = $fields.GetEnumerator() | ForEach-Object {
        [uri]::EscapeDataString($_.Key) + "=" + [uri]::EscapeDataString($_.Value)
    }
    $body = $parts -join "&"
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -MaximumRedirection 0 -ErrorAction Stop
        return @{ Status = [int]$resp.StatusCode; Cookie = $null }
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        return @{ Status = $code; Cookie = $cookie }
    }
}

# 1. 健康检查。
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

try {
    # 2. 管理员基线：临时置已知口令哈希后登录。
    $originalAdminHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
    $escapedHash = $TestBcryptHash.Replace("'", "''")
    Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

    # 3. 登录页可达，含记住我复选框。
    $loginPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/login" -ErrorAction Stop
    Assert-True ($loginPage.StatusCode -eq 200) "登录页 /admin/login 返回 200（实际 $($loginPage.StatusCode)）"
    Assert-True ($loginPage.Content -match 'name="remember_me"') "登录表单含「记住我」复选框"

    # 4. 未勾选记住我：浏览器会话 Cookie，不输出 Max-Age。
    $transient = Submit-Login @{ username = "admin"; password = $FixturePassword }
    Assert-True ($transient.Status -eq 303) "未勾选登录 303 回后台（实际 $($transient.Status)）"
    Assert-True ($transient.Cookie -match "wp_rust_session=") "未勾选登录下发会话 Cookie"
    Assert-True ($transient.Cookie -notmatch "Max-Age=") "未勾选 Cookie 为浏览器会话（无 Max-Age，实际 $($transient.Cookie)）"

    # 5. 勾选记住我：持久 Cookie，Max-Age 为 14 天。
    $remembered = Submit-Login @{ username = "admin"; password = $FixturePassword; remember_me = "1" }
    Assert-True ($remembered.Status -eq 303) "勾选记住我登录 303 回后台（实际 $($remembered.Status)）"
    Assert-True ($remembered.Cookie -match "wp_rust_session=") "勾选登录下发会话 Cookie"
    Assert-True (
        $remembered.Cookie -match ("Max-Age=" + $REMEMBER_MAX_AGE)
    ) "勾选 Cookie 持久 Max-Age=$REMEMBER_MAX_AGE（14 天，实际 $($remembered.Cookie)）"

    # 6. 退出登录：Cookie Max-Age=0 立即清空。
    $rememberedCookie = ($remembered.Cookie -split ";" | Select-Object -First 1)
    try {
        $logout = Invoke-WebRequest -UseBasicParsing -Method Get "$BaseUrl/admin/logout" `
            -Headers (Get-AdminHeaders $BaseUrl $rememberedCookie) -MaximumRedirection 0 -ErrorAction Stop
        $logoutCookie = Get-ResponseHeader $logout "Set-Cookie"
    } catch {
        $logoutCookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
    }
    Assert-True ($logoutCookie -match "Max-Age=0") "退出登录下发清空 Cookie（Max-Age=0，实际 $logoutCookie）"
} finally {
    # 7. 兜底清理：回退管理员口令哈希。
    if ($null -ne $originalAdminHash) {
        $escapedOriginal = $originalAdminHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部登录会话与记住我回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
