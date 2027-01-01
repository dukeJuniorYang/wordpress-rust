<#
.SYNOPSIS
  真实库上的「后台 CSRF 门禁」回归脚本（可复跑、自清理、无副作用）。

.DESCRIPTION
  覆盖 docs/17 G-01（决策：会话级 nonce，请求头 `X-WP-Nonce` 或表单字段 `_wpnonce`）：
    1. 后台页面注入 `var WP_NONCE`（32 位十六进制）；
    2. 带会话但不带 nonce 的写请求 → 403 且 `error=csrf_failed`；
    3. nonce 错误 / 长度不符 → 403；
    4. 正确请求头 nonce → 通过门禁（落到业务 404，证明不是被 CSRF 拦下）；
    5. 表单字段 `_wpnonce` 等价可用；
    6. 匿名写请求仍是 401（不被报成 CSRF 失败）；
    7. 前台页面不注入令牌（避免泄露到不需要的地方）；
    8. 换一个会话后旧 nonce 失效。

  为免副作用，写请求一律打向不存在的文章 ID（`/admin/api/posts/999999/trash`），
  门禁通过后由业务返回 404。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080）。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminCsrfAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = "",
    [string]$MissingPostPath = "/admin/api/posts/999999/trash"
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

# 执行一次请求并返回 @{ Status; Body }，不因非 2xx 抛异常。
function Invoke-Probe {
    param(
        [string]$Method,
        [string]$Path,
        [hashtable]$Headers = @{},
        [string]$Body = "",
        [string]$ContentType = ""
    )
    $request = @{ UseBasicParsing = $true; Method = $Method; Uri = "$BaseUrl$Path"; MaximumRedirection = 0 }
    if ($Headers.Count -gt 0) { $request.Headers = $Headers }
    if ($Body) { $request.Body = $Body }
    if ($ContentType) { $request.ContentType = $ContentType }
    try {
        $resp = Invoke-WebRequest @request
        return @{ Status = [int]$resp.StatusCode; Body = "$($resp.Content)" }
    } catch {
        $response = $_.Exception.Response
        if ($null -eq $response) { throw }
        $status = [int]$response.StatusCode
        # PS 7 把响应体放在 ErrorDetails；取不到再退回直接读内容流。
        $text = ""
        try { $text = "$($_.ErrorDetails.Message)" } catch { }
        if ([string]::IsNullOrWhiteSpace($text)) {
            try { $text = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult() } catch { }
        }
        return @{ Status = $status; Body = $text }
    }
}

function New-LoginCookie([string]$login, [string]$password) {
    $loginBody = "username=" + [uri]::EscapeDataString($login) + "&password=" + [uri]::EscapeDataString($password)
    $first = 0
    $cookie = $null
    try {
        $loginResp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
        # 部分平台 -MaximumRedirection 0 不抛异常而是直接返回 303 响应对象。
        $first = [int]$loginResp.StatusCode
        $cookie = Get-ResponseHeader $loginResp "Set-Cookie"
    } catch {
        $response = $_.Exception.Response
        if ($null -ne $response) {
            $first = [int]$response.StatusCode
            $cookie = Get-ResponseHeader $response "Set-Cookie"
        }
    }
    if (-not $cookie) {
        Write-Host ("[诊断] 状态=$first 口令与 env 相同=$($password -eq $env:WP_TEST_PASSWORD) 口令长度=$($password.Length) 账号=$login")
        throw "登录未下发会话 Cookie（状态码 $first，账号或口令可能不匹配）"
    }
    return ($cookie -split ";" | Select-Object -First 1)
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# CI 基线库里的 admin 口令是占位符，本脚本按名称排序可能最先跑（没人和它抢着改哈希），
# 所以自带预置：登录前把 ID=1 的 user_pass 换成可登录哈希，结束再回退原值。
$originalHash = (Invoke-DbQuery "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-DbQuery "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
$sessionCookie = New-LoginCookie $TestLogin $TestPassword
Assert-True (-not [string]::IsNullOrWhiteSpace($sessionCookie)) "登录成功并取得会话 Cookie"

# ---------- 1. 后台页面注入令牌 ----------
$page = Invoke-WebRequest -UseBasicParsing -Headers @{ Cookie = $sessionCookie } "$BaseUrl/admin/posts"
$html = "$($page.Content)"
$injected = $html -match 'var WP_NONCE="([0-9a-fA-F]+)"'
Assert-True $injected "后台页面注入 var WP_NONCE"
$nonce = if ($injected) { $Matches[1] } else { "" }
Assert-True ($nonce.Length -eq 32) "令牌为 32 位十六进制（实际长度 $($nonce.Length)）"

# ---------- 2. 带会话但不带 nonce → 403 ----------
$noNonce = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie }
Assert-True ($noNonce.Status -eq 403) "缺少 nonce 的写请求返回 403（实际 $($noNonce.Status)）"
Assert-True ($noNonce.Body -match "csrf_failed") "403 响应体标记 error=csrf_failed"

# ---------- 3. nonce 错误 / 长度不符 → 403 ----------
$wrong = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie; "X-WP-Nonce" = ("0" * 32) }
Assert-True ($wrong.Status -eq 403) "错误的 nonce 返回 403（实际 $($wrong.Status)）"
$short = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie; "X-WP-Nonce" = "abc" }
Assert-True ($short.Status -eq 403) "长度不符的 nonce 返回 403（实际 $($short.Status)）"

# ---------- 4. 正确请求头 nonce → 通过门禁（业务 404） ----------
$ok = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie; "X-WP-Nonce" = $nonce }
Assert-True ($ok.Status -eq 404) "正确 nonce 通过门禁并落到业务 404（实际 $($ok.Status)）"

# ---------- 5. 表单字段 _wpnonce 等价 ----------
$formBody = "_wpnonce=$nonce"
$form = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie } -Body $formBody -ContentType "application/x-www-form-urlencoded"
Assert-True ($form.Status -eq 404) "表单字段 _wpnonce 同样通过门禁（实际 $($form.Status)）"
$formBad = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $sessionCookie } -Body "_wpnonce=deadbeef" -ContentType "application/x-www-form-urlencoded"
Assert-True ($formBad.Status -eq 403) "表单字段 nonce 错误同样 403（实际 $($formBad.Status)）"

# ---------- 6. 匿名写请求仍是 401 ----------
$anon = Invoke-Probe -Method Post -Path $MissingPostPath
Assert-True ($anon.Status -eq 401) "匿名写请求返回 401 而不是 403（实际 $($anon.Status)）"

# ---------- 7. 读请求不需要令牌 ----------
$read = Invoke-Probe -Method Get -Path "/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
Assert-True ($read.Status -eq 200) "读请求不需要 nonce（实际 $($read.Status)）"

# ---------- 8. 前台页面不注入令牌 ----------
$front = Invoke-WebRequest -UseBasicParsing "$BaseUrl/"
Assert-True (-not ("$($front.Content)" -match "WP_NONCE")) "前台页面不注入后台令牌"

# ---------- 9. 换会话后旧 nonce 失效 ----------
$secondCookie = New-LoginCookie $TestLogin $TestPassword
$reused = Invoke-Probe -Method Post -Path $MissingPostPath -Headers @{ Cookie = $secondCookie; "X-WP-Nonce" = $nonce }
Assert-True ($reused.Status -eq 403) "新会话不接受旧会话的 nonce（实际 $($reused.Status)）"
} finally {
    $escapedOriginal = $originalHash.Replace("'", "''")
    try { Invoke-DbQuery "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null } catch { }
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
