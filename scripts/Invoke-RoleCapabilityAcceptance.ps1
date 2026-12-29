<#
.SYNOPSIS
  真实 MySQL 库上的角色能力分组放行回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 T-08-3 / Q8：后台路由按细分能力放行，越权沿用未登录口径（页面 303 跳登录，
  API 401 JSON），不细分 403。
    1. 预置 author 角色夹具用户（AccessAdmin + ManagePosts + ManageMedia），登录后：
       - 允许访问：后台首页、文章页/API、媒体页/API；
       - 拒绝访问：分类标签页/API、设置页/API、评论页/API；
    2. 管理员基线：临时置已知口令哈希后登录，确认仍可访问被 author 拒绝的分组，行为不变；
    3. 清理：finally 删除夹具用户及其 usermeta，回退管理员口令哈希。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-RoleCapabilityAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$FixtureLogin = "rust_author",
    [string]$FixturePassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$fixtureUserId = 0
$originalAdminHash = $null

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

function Invoke-Login([string]$login, [string]$password) {
    $body = "username=" + [uri]::EscapeDataString($login) + "&password=" + [uri]::EscapeDataString($password)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0 | Out-Null
        return $null
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        if ($code -eq 303 -and $cookie -match "wp_rust_session=") {
            return ($cookie -split ";" | Select-Object -First 1)
        }
        return $null
    }
}

# 页面越权：303 跳登录页；API 越权：401。
function Assert-Denied([string]$path, [string]$cookie) {
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl$path" -Headers @{ Cookie = $cookie } `
            -MaximumRedirection 0 -ErrorAction Stop | Out-Null
        Assert-True $false "越权访问 $path 应被拦截，实际 200"
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        if ($path.StartsWith("/admin/api/")) {
            Assert-True ($code -eq 401) "越权 API $path 返回 401（实际 $code）"
        } else {
            $location = Get-ResponseHeader $_.Exception.Response "Location"
            Assert-True (
                $code -eq 303 -and $location -eq "/admin/login"
            ) "越权页面 $path 303 跳登录（实际 $code -> $location）"
        }
    }
}

function Assert-Allowed([string]$path, [string]$cookie) {
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl$path" `
            -Headers @{ Cookie = $cookie } -MaximumRedirection 0 -ErrorAction Stop
        Assert-True ($resp.StatusCode -eq 200) "允许访问 $path 返回 200（实际 $($resp.StatusCode)）"
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        Assert-True $false "允许访问 $path 应 200，实际 $code"
    }
}

# 1. 健康检查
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
$escapedEmail = "$FixtureLogin@example.test".Replace("'", "''")
$escapedHash = $TestBcryptHash.Replace("'", "''")
$capabilities = "a:1:{s:6:`"author`";b:1;}"

try {
    # 3. 插入 author 夹具用户与角色元数据。
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}users (user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name) VALUES ('$escapedLogin', '$escapedHash', '$escapedLogin', '$escapedEmail', '', '2026-01-01 00:00:00', '回归作者');" | Out-Null
    $fixtureUserId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
    Assert-True ($fixtureUserId -gt 0) "夹具用户落库（id=$fixtureUserId）"
    $escapedCap = $capabilities.Replace("'", "''")
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}usermeta (user_id, meta_key, meta_value) VALUES ($fixtureUserId, 'wp_capabilities', '$escapedCap');" | Out-Null

    # 4. 夹具登录。
    $fixtureCookie = Invoke-Login $FixtureLogin $FixturePassword
    Assert-True ($null -ne $fixtureCookie) "author 夹具登录成功并下发会话 Cookie"

    if ($fixtureCookie) {
        # 后台首页自身 303 跳 /admin/posts；允许访问仅校验未被能力中间件拦截。
        try {
            $home = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin" -Headers @{ Cookie = $fixtureCookie } -MaximumRedirection 0 -ErrorAction Stop
            Assert-True $false "后台首页应 303 跳转，实际 $($home.StatusCode)"
        } catch {
            $code = [int]$_.Exception.Response.StatusCode
            $location = Get-ResponseHeader $_.Exception.Response "Location"
            Assert-True (
                $code -eq 303 -and $location -eq "/admin/posts"
            ) "后台首页 303 跳 /admin/posts（实际 $code -> $location）"
        }

        # author 允许：文章 / 媒体。
        foreach ($path in @("/admin/posts", "/admin/api/posts", "/admin/media", "/admin/api/media")) {
            Assert-Allowed $path $fixtureCookie
        }

        # author 拒绝：分类标签 / 设置 / 评论。
        foreach ($path in @(
            "/admin/terms", "/admin/api/terms",
            "/admin/settings", "/admin/api/settings",
            "/admin/comments", "/admin/api/comments"
        )) {
            Assert-Denied $path $fixtureCookie
        }
    }

    # 5. 管理员基线：临时置已知哈希，确认全量分组仍可访问。
    $originalAdminHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
    Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null
    $adminCookie = Invoke-Login "admin" $FixturePassword
    Assert-True ($null -ne $adminCookie) "管理员基线登录成功"
    if ($adminCookie) {
        foreach ($path in @("/admin/terms", "/admin/api/terms", "/admin/settings", "/admin/api/settings", "/admin/comments", "/admin/api/comments")) {
            Assert-Allowed $path $adminCookie
        }
    }
} finally {
    # 6. 兜底清理：删除夹具用户与元数据，回退管理员口令哈希。
    if ($fixtureUserId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$fixtureUserId;" | Out-Null
    }
    if ($null -ne $originalAdminHash) {
        $escapedOriginal = $originalAdminHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 7. 清理核验。
$leftoverAfter = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
Assert-True ($leftoverAfter -eq 0) "结束后夹具用户已清理"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部角色能力放行回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
