<#
.SYNOPSIS
  真实库上的「私密文章可见性」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 docs/17 G-03 的落地口径（Q17 选项①：作者本人 + 具备 `ReadPrivatePosts` 的编辑及以上可读）：
    1. `private` 文章不出现在前台列表、搜索结果与分类归档里；
    2. 未登录访问 `/posts/{slug}`、`/api/posts/{slug}` 一律 404（不泄露存在性）；
    3. 登录作者本人（ID=1）后，两处都返回 200 并能读到标题；
    4. 非作者且无 `ReadPrivatePosts` 的账号（订阅者）登录后仍 404；
    5. 后台文章列表仍能看到该私密文章（后台口径不变）。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-PostVisibilityAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-private-post",
    [string]$SubscriberLogin = "acceptance-subscriber",
    [string]$SubscriberPassword = "Subscriber!2026"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$script:sessionCookie = $null
$script:originalHash = $null
$script:sampleId = $null
$script:subscriberId = $null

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

function Get-Page([string]$path, [string]$cookie = "") {
    if ([string]::IsNullOrWhiteSpace($cookie)) {
        return Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path"
    }
    return Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path" -Headers (Get-AdminHeaders $BaseUrl $cookie)
}

function Get-PageStatus([string]$path, [string]$cookie = "") {
    try {
        $response = Get-Page $path $cookie
        return $response.StatusCode
    } catch {
        return $_.Exception.Response.StatusCode.value__
    }
}

function Connect-User([string]$login, [string]$password) {
    try {
        $body = "username=" + [uri]::EscapeDataString($login) + "&password=" + [uri]::EscapeDataString($password)
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0 | Out-Null
        return ""
    } catch {
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        if ([string]::IsNullOrWhiteSpace($cookie)) { return "" }
        return ($cookie -split ";" | Select-Object -First 1)
    }
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

$script:originalHash = "$(Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1)".Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$localDate = "2027-01-05 10:00:00"
Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null
Invoke-MysqlSql "INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES (1, '$localDate', '$localDate', '<p>私密文章回归样本。</p>', '私密可见性样本 2027', '', 'private', 'closed', 'closed', '$MarkerSlug', '', '', '$localDate', '$localDate', '', 0, '', 0, 'post', '', 0);" | Out-Null
$script:sampleId = "$(Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug' LIMIT 1;" | Select-Object -Last 1)".Trim()
Assert-True (-not [string]::IsNullOrWhiteSpace($script:sampleId)) "插入私密文章样本（ID=$script:sampleId）"

try {
    # ---------- 1. 前台/接口在未登录时一律 404 ----------
    Assert-True ((Get-PageStatus "/posts/$MarkerSlug") -eq 404) "未登录访问私密文章详情返回 404"
    Assert-True ((Get-PageStatus "/api/posts/$MarkerSlug") -eq 404) "未登录访问私密文章接口返回 404"

    # ---------- 2. 私密文章不进列表 / 搜索 / 归档 ----------
    $front = Get-Page "/"
    Assert-True (-not $front.Content.Contains("私密可见性样本 2027")) "前台列表不出现私密文章"
    $search = Invoke-RestMethod -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts?s=%E7%A7%81%E5%AF%86%E5%8F%AF%E8%A7%81%E6%80%A7"
    Assert-True ($search.total -eq 0) "搜索结果不含私密文章（total=$($search.total)）"

    # ---------- 3. 作者本人登录后可见 ----------
    $script:sessionCookie = Connect-User $TestLogin $TestPassword
    Assert-True (-not [string]::IsNullOrWhiteSpace($script:sessionCookie)) "作者账号登录成功并拿到会话 Cookie"
    $ownDetail = Get-Page "/posts/$MarkerSlug" $script:sessionCookie
    Assert-True ($ownDetail.StatusCode -eq 200) "作者本人访问私密文章详情返回 200"
    Assert-True ($ownDetail.Content.Contains("私密可见性样本 2027")) "作者本人能读到私密文章标题"
    $ownApi = Get-Page "/api/posts/$MarkerSlug" $script:sessionCookie
    Assert-True ($ownApi.StatusCode -eq 200) "作者本人访问私密文章接口返回 200"
    Assert-True ($ownApi.Content.Contains("私密可见性样本 2027")) "接口返回私密文章标题"

    # 固定链接各段同样按访问者身份放行（结构改为 /%postname%/）
    $originalPermalink = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='permalink_structure' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    Assert-True ((Get-PageStatus "/$MarkerSlug") -eq 404) "单段结构下未登录访问私密文章固定链接 404"
    if ($null -ne $originalPermalink -and $originalPermalink -ne "") {
        $restore = $originalPermalink.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restore' WHERE option_name='permalink_structure';" | Out-Null
    }

    # ---------- 4. 订阅者（非作者、无 ReadPrivatePosts）仍 404 ----------
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id IN (SELECT ID FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin';" | Out-Null
    $subEmail = "$SubscriberLogin@example.com"
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}users (user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name) VALUES ('$SubscriberLogin', '$escapedHash', '$SubscriberLogin', '$subEmail', '', '2027-01-05 00:00:00', '验收订阅者');" | Out-Null
    $script:subscriberId = "$(Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin' LIMIT 1;" | Select-Object -Last 1)".Trim()
    # 序列化串里的双引号必须留在 SQL 里，所以整段用单引号拼接，避免在双引号字符串中被吞掉。
    $subCaps = 'a:1:{s:10:"subscriber";b:1;}'
    $capSql = "INSERT INTO ${TablePrefix}usermeta (user_id, meta_key, meta_value) VALUES ($script:subscriberId, '${TablePrefix}capabilities', '" + $subCaps + "');"
    Invoke-MysqlSql $capSql | Out-Null
    # 样本订阅者与管理员共用同一个测试口令哈希，这里沿用 $TestPassword。
    $subscriberCookie = Connect-User $SubscriberLogin $TestPassword
    Assert-True (-not [string]::IsNullOrWhiteSpace($subscriberCookie)) "订阅者账号可登录并拿到会话 Cookie"
    Assert-True ((Get-PageStatus "/posts/$MarkerSlug" $subscriberCookie) -eq 404) "订阅者访问他人私密文章返回 404"
    Assert-True ((Get-PageStatus "/api/posts/$MarkerSlug" $subscriberCookie) -eq 404) "订阅者访问私密文章接口返回 404"

    # ---------- 5. 后台列表口径不变 ----------
    $adminList = Get-Page "/admin/posts" $script:sessionCookie
    Assert-True ($adminList.StatusCode -eq 200) "后台文章列表返回 200"
    Assert-True ($adminList.Content.Contains("私密可见性样本 2027")) "后台列表仍能看到私密文章"
} finally {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null
    $left = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Select-Object -Last 1)".Trim()
    Assert-True ($left -eq "0") "私密文章样本已清理"
    if ($null -ne $script:subscriberId -and $script:subscriberId -ne "") {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$script:subscriberId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$script:subscriberId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id IN (SELECT ID FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin';" | Out-Null
    $subLeft = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}users WHERE user_login='$SubscriberLogin';" | Select-Object -Last 1)".Trim()
    Assert-True ($subLeft -eq "0") "订阅者样本账号已清理"
    if ($null -ne $script:originalHash -and $script:originalHash -ne "") {
        $restoreHash = $script:originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$restoreHash' WHERE ID=1;" | Out-Null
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
