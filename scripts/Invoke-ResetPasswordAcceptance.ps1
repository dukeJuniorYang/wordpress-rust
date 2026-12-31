<#
.SYNOPSIS
  真实 MySQL 库上的找回密码最小通路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #16 找回密码：
    1. GET /forgot-password 返回表单，含登录名/邮箱字段；
    2. POST /api/forgot-password 命中夹具用户 → 200 统一提示，DB 落一条一次性令牌；
    3. GET /reset-password?token= 有效令牌 → 200，渲染新密码表单；
    4. POST /api/reset-password 两次密码一致 → 303 跳登录页，DB 哈希更新、令牌被作废；
    5. 令牌一次性：重复使用返回 400；无效令牌 GET 返回 400；
    6. 不存在账号请求找回 → 200 统一提示，DB 不新增令牌（不枚举账号）；
    7. 清理：删除夹具用户、usermeta 与令牌。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与夹具清理。

.EXAMPLE
  pwsh -File scripts/Invoke-ResetPasswordAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$FixtureLogin = "rust_reset",
    [string]$FixturePassword = ""
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$fixtureUserId = 0
$newPassword = "NewReset!2026"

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

function Submit-Form([string]$path, [hashtable]$fields) {
    $parts = $fields.GetEnumerator() | ForEach-Object {
        [uri]::EscapeDataString($_.Key) + "=" + [uri]::EscapeDataString($_.Value)
    }
    $body = $parts -join "&"
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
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

$tokenTable = "${TablePrefix}password_reset_tokens"

# 1. 健康检查。
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 清理可能残留的夹具与令牌，避免重跑冲突。
$leftover = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$FixtureLogin';"
if ($leftover -gt 0) {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$leftover;" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$leftover;" | Out-Null
}
Invoke-MysqlSql "DELETE FROM ${tokenTable} WHERE token LIKE 'rust-reset-%';" | Out-Null

$escapedLogin = $FixtureLogin.Replace("'", "''")
$fixtureEmail = "$FixtureLogin@example.test"
$capKey = "${TablePrefix}capabilities"

try {
    # 3. 直接在真实库建夹具用户（subscriber），记录原占位哈希。
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}users (user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name) VALUES ('$escapedLogin', 'PLACEHOLDER_NOT_A_REAL_HASH', '$escapedLogin', '$fixtureEmail', '', NOW(), '找回夹具');" | Out-Null
    $fixtureUserId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
    Assert-True ($fixtureUserId -gt 0) "夹具用户已落库（id=$fixtureUserId）"
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}usermeta (user_id, meta_key, meta_value) VALUES ($fixtureUserId, '$capKey', 'a:1:{s:10:`"subscriber`";b:1;}');" | Out-Null
    $originalHash = Get-Single "SELECT user_pass FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"

    # 4. 找回密码表单可达。
    $forgotPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/forgot-password" -ErrorAction Stop
    Assert-True ($forgotPage.StatusCode -eq 200) "找回页 /forgot-password 返回 200（实际 $($forgotPage.StatusCode)）"
    Assert-True ($forgotPage.Content -match 'name="login_or_email"') "找回表单含登录名/邮箱字段"

    # 5. 命中夹具用户（按登录名）请求找回 → 200 统一提示，DB 落一条令牌。
    $forgot = Submit-Form "/api/forgot-password" @{ login_or_email = $FixtureLogin }
    Assert-True ($forgot.Status -eq 200) "存在账号请求找回返回 200（实际 $($forgot.Status)）"

    $tokenCount = Get-Scalar "SELECT COUNT(*) FROM ${tokenTable} WHERE user_id=$fixtureUserId;"
    Assert-True ($tokenCount -eq 1) "DB 落一条一次性令牌（实际 $tokenCount 条）"

    $token = Get-Single "SELECT token FROM ${tokenTable} WHERE user_id=$fixtureUserId LIMIT 1;"
    Assert-True (-not [string]::IsNullOrWhiteSpace($token)) "令牌非空（长度 $($token.Length)）"
    $expiresAt = Get-Scalar "SELECT expires_at FROM ${tokenTable} WHERE token='$token';"
    $now = [int64]([DateTimeOffset]::Now.ToUnixTimeSeconds())
    Assert-True ($expiresAt -gt $now) "令牌在有效期内（expires_at=$expiresAt now=$now）"

    # 6. 有效令牌进入重置页。
    $resetPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/reset-password?token=$token" -ErrorAction Stop
    Assert-True ($resetPage.StatusCode -eq 200) "有效令牌重置页返回 200（实际 $($resetPage.StatusCode)）"
    Assert-True ($resetPage.Content -match "name=`"token`" value=`"$token`"") "重置表单携带隐藏令牌"
    Assert-True ($resetPage.Content -match 'name="password2"') "重置表单含确认密码字段"

    # 7. 提交新密码（两次一致）→ 303 跳登录页，DB 哈希更新、令牌作废。
    $reset = Submit-Form "/api/reset-password" @{
        token    = $token
        password = $newPassword
        password2 = $newPassword
    }
    Assert-True ($reset.Status -eq 303) "重置提交 303 跳登录页（实际 $($reset.Status)）"
    Assert-True ($reset.Location -eq "/admin/login") "重置后跳转 /admin/login（实际 $($reset.Location)）"

    $newHash = Get-Single "SELECT user_pass FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    Assert-True ($newHash -ne $originalHash) "口令哈希已更新"
    Assert-True ($newHash -ne $newPassword) "新密码未落明文"
    Assert-True (-not [string]::IsNullOrWhiteSpace($newHash)) "新哈希非空"
    $consumedCount = Get-Scalar "SELECT COUNT(*) FROM ${tokenTable} WHERE user_id=$fixtureUserId;"
    Assert-True ($consumedCount -eq 0) "令牌已一次性作废（剩余 $consumedCount 条）"

    # 8. 令牌一次性：重复使用返回 400。
    $reuse = Submit-Form "/api/reset-password" @{
        token    = $token
        password = $newPassword
        password2 = $newPassword
    }
    Assert-True ($reuse.Status -eq 400) "作废令牌重复使用返回 400（实际 $($reuse.Status)）"

    # 9. 无效令牌访问重置页返回 400。
    try {
        $badPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/reset-password?token=not-exists-token" -ErrorAction Stop
        Assert-True ($badPage.StatusCode -eq 400) "无效令牌重置页返回 400（实际 $($badPage.StatusCode)）"
    } catch {
        Assert-True ([int]$_.Exception.Response.StatusCode -eq 400) "无效令牌重置页返回 400（实际 $([int]$_.Exception.Response.StatusCode)）"
    }

    # 10. 不存在账号请求找回 → 200 统一提示，DB 不新增令牌。
    $beforeNobody = Get-Scalar "SELECT COUNT(*) FROM ${tokenTable};"
    $nobody = Submit-Form "/api/forgot-password" @{ login_or_email = "nobody_reset" }
    Assert-True ($nobody.Status -eq 200) "不存在账号请求找回返回 200（实际 $($nobody.Status)）"
    $afterNobody = Get-Scalar "SELECT COUNT(*) FROM ${tokenTable};"
    Assert-True ($afterNobody -eq $beforeNobody) "不存在账号不新增令牌（$beforeNobody -> $afterNobody）"
} finally {
    # 11. 兜底清理：删除夹具用户、usermeta 与令牌。
    if ($fixtureUserId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${tokenTable} WHERE user_id=$fixtureUserId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$fixtureUserId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${tokenTable} WHERE token LIKE 'rust-reset-%';" | Out-Null
}

# 12. 清理核验。
$leftoverAfter = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
Assert-True ($leftoverAfter -eq 0) "结束后夹具用户已清理"
$tokenLeftover = Get-Scalar "SELECT COUNT(*) FROM ${tokenTable} WHERE user_id=$fixtureUserId;"
Assert-True ($tokenLeftover -eq 0) "结束后夹具令牌已清理"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部找回密码回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
