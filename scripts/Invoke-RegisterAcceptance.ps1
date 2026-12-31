<#
.SYNOPSIS
  真实 MySQL 库上的公开注册最小通路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #16 公开注册：
    1. GET /register 返回注册表单，含登录名 / 邮箱 / 密码字段；
    2. POST 合法注册 → 303 跳 /admin/login，DB 核验用户落库、角色 subscriber、密码为哈希；
    3. 重复登录名返回 409，重复邮箱返回 409，非法邮箱返回 400；
    4. 清理：删除夹具用户及其 usermeta。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与夹具清理。

.EXAMPLE
  pwsh -File scripts/Invoke-RegisterAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$FixtureLogin = "rust_register",
    [string]$FixturePassword = ""
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$fixtureUserId = 0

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

function Get-Single([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($null -eq $line) { return "" }
    return $line.Trim()
}

function Submit-Register([hashtable]$fields) {
    $parts = $fields.GetEnumerator() | ForEach-Object {
        [uri]::EscapeDataString($_.Key) + "=" + [uri]::EscapeDataString($_.Value)
    }
    $body = $parts -join "&"
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/api/register" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -MaximumRedirection 0 -ErrorAction Stop
        return @{ Status = [int]$resp.StatusCode; Location = $null; Body = $resp.Content }
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        $location = $null
        try { $location = ($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1) } catch {}
        $body = ""
        try { $body = $_.Exception.Response.Body } catch {}
        return @{ Status = $code; Location = $location; Body = $body }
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

# 2. 清理可能残留的夹具用户，避免重跑冲突。
$leftover = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$FixtureLogin';"
if ($leftover -gt 0) {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$leftover;" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$leftover;" | Out-Null
}

$escapedLogin = $FixtureLogin.Replace("'", "''")
$fixtureEmail = "$FixtureLogin@example.test"
$capKey = "${TablePrefix}capabilities"

try {
    # 3. 注册表单可达。
    $registerPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/register" -ErrorAction Stop
    Assert-True ($registerPage.StatusCode -eq 200) "注册页 /register 返回 200（实际 $($registerPage.StatusCode)）"
    Assert-True ($registerPage.Content -match 'name="user_login"') "注册表单含登录名字段"
    Assert-True ($registerPage.Content -match 'name="user_email"') "注册表单含邮箱字段"
    Assert-True ($registerPage.Content -match 'name="password"') "注册表单含密码字段"

    # 4. 合法注册。
    $created = Submit-Register @{
        user_login   = $FixtureLogin
        user_email   = $fixtureEmail
        display_name = "注册用户"
        password     = $FixturePassword
    }
    Assert-True ($created.Status -eq 303) "合法注册 303 跳登录页（实际 $($created.Status)）"
    Assert-True ($created.Location -eq "/admin/login") "注册后跳转 /admin/login（实际 $($created.Location)）"

    $fixtureUserId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
    Assert-True ($fixtureUserId -gt 0) "夹具用户已落库（id=$fixtureUserId）"

    $dbEmail = Get-Single "SELECT user_email FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbName = Get-Single "SELECT display_name FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbPass = Get-Single "SELECT user_pass FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbRoles = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='$capKey';"
    Assert-True ($dbEmail -eq $fixtureEmail) "落库邮箱正确（实际 $dbEmail）"
    Assert-True ($dbName -eq "注册用户") "落库显示名正确（实际 $dbName）"
    Assert-True ($dbRoles -match "subscriber") "新注册角色为 subscriber（实际 $dbRoles）"
    Assert-True (-not [string]::IsNullOrWhiteSpace($dbPass)) "密码哈希非空"
    Assert-True ($dbPass -ne $FixturePassword) "密码未落明文"
    Assert-True ($dbPass.Length -gt 20) "密码为哈希串（长度 $($dbPass.Length)）"

    # 5. 重复登录名 → 409。
    $dupLogin = Submit-Register @{
        user_login   = $FixtureLogin
        user_email   = "dup-login@example.test"
        display_name = "重复登录名"
        password     = $FixturePassword
    }
    Assert-True ($dupLogin.Status -eq 409) "重复登录名返回 409（实际 $($dupLogin.Status)）"

    # 6. 重复邮箱 → 409。
    $dupEmail = Submit-Register @{
        user_login   = "rust_register_email"
        user_email   = $fixtureEmail
        display_name = "重复邮箱"
        password     = $FixturePassword
    }
    Assert-True ($dupEmail.Status -eq 409) "重复邮箱返回 409（实际 $($dupEmail.Status)）"

    # 7. 非法邮箱 → 400。
    $badEmail = Submit-Register @{
        user_login   = "rust_register_bad"
        user_email   = "not-an-email"
        display_name = "坏邮箱"
        password     = $FixturePassword
    }
    Assert-True ($badEmail.Status -eq 400) "非法邮箱返回 400（实际 $($badEmail.Status)）"
} finally {
    # 8. 兜底清理：删除夹具用户与元数据。
    if ($fixtureUserId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$fixtureUserId;" | Out-Null
    }
    # 冲突用例可能残留的其他夹具一并清理。
    foreach ($login in @("rust_register_email", "rust_register_bad")) {
        $id = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$login';"
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$id;" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$id;" | Out-Null
        }
    }
}

# 9. 清理核验。
$leftoverAfter = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
Assert-True ($leftoverAfter -eq 0) "结束后夹具用户已清理"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部公开注册回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
