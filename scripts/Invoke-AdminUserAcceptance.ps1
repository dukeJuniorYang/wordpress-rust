<#
.SYNOPSIS
  真实 MySQL 库上的后台用户管理（#16 用户管理页/API）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖后台用户列表 / 新建 / 编辑链路，复用 repo 双侧已落地的 CRUD：
    1. 管理员登录后访问用户列表页 / 列表 API / 新建表单，均返回 200；
    2. 新建用户（author 角色 + 明文密码经服务端哈希落库），303 回列表；
       DB 核验登录名 / 邮箱 / 显示名 / 角色落库，密码为哈希而非明文；
    3. 编辑用户（改显示名 / 邮箱 / 角色为 editor，密码留空不修改），303 回列表；
       DB 核验更新生效且密码哈希未变；
    4. 重复登录名返回 409，非法邮箱返回 400；未登录访问用户页被拦截；
    5. 清理：删除夹具用户及其 usermeta，回退管理员口令哈希。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminUserAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$FixtureLogin = "rust_user_reg",
    [string]$FixturePassword = "",
    [string]$TestBcryptHash = ""
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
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

function Submit-Form([string]$path, [hashtable]$fields, [string]$cookie) {
    $parts = $fields.GetEnumerator() | ForEach-Object {
        [uri]::EscapeDataString($_.Key) + "=" + [uri]::EscapeDataString($_.Value)
    }
    $body = $parts -join "&"
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -Headers (Get-AdminHeaders $BaseUrl $cookie) -MaximumRedirection 0 -ErrorAction Stop
        return @{ Status = [int]$resp.StatusCode; Location = $null }
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        $location = Get-ResponseHeader $_.Exception.Response "Location"
        return @{ Status = $code; Location = $location }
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
$capKey = "${TablePrefix}capabilities"

try {
    # 3. 管理员基线：临时置已知口令哈希后登录。
    $originalAdminHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
    $escapedHash = $TestBcryptHash.Replace("'", "''")
    Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null
    $adminCookie = Invoke-Login "admin" $FixturePassword
    Assert-True ($null -ne $adminCookie) "管理员登录成功并下发会话 Cookie"

    if (-not $adminCookie) { throw "未取得管理员会话，中止后续用例" }

    # 4. 列表页 / 列表 API / 新建表单可达。
    $listPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/users" -Headers (Get-AdminHeaders $BaseUrl $adminCookie) -ErrorAction Stop
    Assert-True ($listPage.StatusCode -eq 200) "用户列表页 /admin/users 返回 200（实际 $($listPage.StatusCode)）"
    Assert-True ($listPage.Content -match "用户后台") "用户列表页已渲染（含标题「用户后台」）"

    $listApi = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/api/users" -Headers (Get-AdminHeaders $BaseUrl $adminCookie) -ErrorAction Stop
    Assert-True ($listApi.StatusCode -eq 200) "用户列表 API /admin/api/users 返回 200（实际 $($listApi.StatusCode)）"

    $newPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/users/new" -Headers (Get-AdminHeaders $BaseUrl $adminCookie) -ErrorAction Stop
    Assert-True ($newPage.StatusCode -eq 200) "新建用户表单页返回 200（实际 $($newPage.StatusCode)）"
    Assert-True ($newPage.Content -match "name=`"user_login`"") "新建表单含登录名字段"

    # 5. 新建用户：author 角色 + 明文密码。
    $create = Submit-Form "/admin/api/users/new" @{
        user_login   = $FixtureLogin
        user_email   = "$FixtureLogin@example.test"
        display_name = "回归用户"
        role         = "author"
        password     = $FixturePassword
    } $adminCookie
    Assert-True ($create.Status -eq 303) "新建用户 303 回列表（实际 $($create.Status)）"
    Assert-True ($create.Location -eq "/admin/users") "新建后跳转回 /admin/users（实际 $($create.Location)）"

    $fixtureUserId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
    Assert-True ($fixtureUserId -gt 0) "夹具用户已落库（id=$fixtureUserId）"

    $dbEmail = Get-Single "SELECT user_email FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbName = Get-Single "SELECT display_name FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbPass = Get-Single "SELECT user_pass FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbRoles = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='$capKey';"
    Assert-True ($dbEmail -eq "$FixtureLogin@example.test") "落库邮箱正确（实际 $dbEmail）"
    Assert-True ($dbName -eq "回归用户") "落库显示名正确（实际 $dbName）"
    Assert-True ($dbRoles -match "author") "落库角色含 author（实际 $dbRoles）"
    Assert-True (-not [string]::IsNullOrWhiteSpace($dbPass)) "密码哈希非空"
    Assert-True ($dbPass -ne $FixturePassword) "密码未落明文"
    Assert-True ($dbPass.Length -gt 20) "密码为哈希串（长度 $($dbPass.Length)）"

    # 6. 编辑用户：改显示名 / 邮箱 / 角色为 editor，密码留空不修改；
    #    同时写入昵称 / 名 / 姓 / 简介（usermeta），DB 核验落库并回显。
    $editedEmail = "$FixtureLogin-edit@example.test"
    $edit = Submit-Form "/admin/api/users/$fixtureUserId/edit" @{
        display_name = "回归用户改"
        user_email   = $editedEmail
        role         = "editor"
        password     = ""
        nickname     = "回归昵称"
        first_name   = "名一"
        last_name    = "姓二"
        description  = "回归简介"
    } $adminCookie
    Assert-True ($edit.Status -eq 303) "编辑用户 303 回列表（实际 $($edit.Status)）"

    $dbEmail2 = Get-Single "SELECT user_email FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbName2 = Get-Single "SELECT display_name FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    $dbRoles2 = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='$capKey';"
    $dbPass2 = Get-Single "SELECT user_pass FROM ${TablePrefix}users WHERE ID=$fixtureUserId;"
    Assert-True ($dbName2 -eq "回归用户改") "编辑后显示名更新（实际 $dbName2）"
    Assert-True ($dbEmail2 -eq $editedEmail) "编辑后邮箱更新（实际 $dbEmail2）"
    Assert-True ($dbRoles2 -match "editor") "编辑后角色含 editor（实际 $dbRoles2）"
    Assert-True ($dbPass2 -eq $dbPass) "密码留空时哈希未变"

    $dbNick = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='nickname';"
    $dbFirst = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='first_name';"
    $dbLast = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='last_name';"
    $dbDesc = Get-Single "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId AND meta_key='description';"
    Assert-True ($dbNick -eq "回归昵称") "昵称落库（实际 $dbNick）"
    Assert-True ($dbFirst -eq "名一") "名落库（实际 $dbFirst）"
    Assert-True ($dbLast -eq "姓二") "姓落库（实际 $dbLast）"
    Assert-True ($dbDesc -eq "回归简介") "简介落库（实际 $dbDesc）"

    $editPage = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/users/$fixtureUserId/edit" -Headers (Get-AdminHeaders $BaseUrl $adminCookie) -ErrorAction Stop
    Assert-True ($editPage.StatusCode -eq 200) "编辑用户表单页返回 200（实际 $($editPage.StatusCode)）"
    Assert-True ($editPage.Content -match 'name="nickname" value="回归昵称"') "编辑页回显昵称"
    Assert-True ($editPage.Content -match 'name="first_name" value="名一"') "编辑页回显名"
    Assert-True ($editPage.Content -match 'name="last_name" value="姓二"') "编辑页回显姓"
    Assert-True ($editPage.Content -match 'name="description">回归简介<') "编辑页回显简介"

    # 7. 校验：重复登录名 409；非法邮箱 400。
    $dup = Submit-Form "/admin/api/users/new" @{
        user_login   = $FixtureLogin
        user_email   = "dup@example.test"
        display_name = "重复"
        role         = "subscriber"
        password     = $FixturePassword
    } $adminCookie
    Assert-True ($dup.Status -eq 409) "重复登录名返回 409（实际 $($dup.Status)）"

    $badEmail = Submit-Form "/admin/api/users/new" @{
        user_login   = "rust_bad_email"
        user_email   = "not-an-email"
        display_name = "坏邮箱"
        role         = "subscriber"
        password     = $FixturePassword
    } $adminCookie
    Assert-True ($badEmail.Status -eq 400) "非法邮箱返回 400（实际 $($badEmail.Status)）"

    # 8. 未登录访问用户页被拦截（303 跳登录或 401）。
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/admin/users" -MaximumRedirection 0 -ErrorAction Stop | Out-Null
        Assert-True $false "未登录访问 /admin/users 应被拦截，实际 200"
    } catch {
        $code = [int]$_.Exception.Response.StatusCode
        Assert-True (($code -eq 303) -or ($code -eq 401)) "未登录访问 /admin/users 被拦截（实际 $code）"
    }
} finally {
    # 9. 兜底清理：删除夹具用户与元数据，回退管理员口令哈希。
    if ($fixtureUserId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$fixtureUserId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$fixtureUserId;" | Out-Null
    }
    if ($null -ne $originalAdminHash) {
        $escapedOriginal = $originalAdminHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 10. 清理核验。
$leftoverAfter = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$escapedLogin';"
Assert-True ($leftoverAfter -eq 0) "结束后夹具用户已清理"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部后台用户管理回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
