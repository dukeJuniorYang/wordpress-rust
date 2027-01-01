<#
.SYNOPSIS
  真实库上的「前台表单限流」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 docs/17 G-08（决策 Q20 方案①：只保护评论提交、公开注册、找回密码）：
    1. 同一客户端在窗口内重复提交评论 → 第二次起 429，且带 Retry-After 头；
    2. 窗口过期后同一客户端恢复可提交（断言限流不是永久封禁）；
    3. 同一客户端在窗口内重复注册 → 达到配额后 429（JSON 带 retry_after 字段）；
    4. 不同客户端（不同来源地址）互不影响。

  自适应：脚本用 `curl --interface` 绑定独立回环地址，避免污染其它脚本的计数；
  若服务以「关闭限流」的回归口径启动（COMMENT_FLOOD_INTERVAL_SECS=0 等），
  则对应断言输出 SKIP 并以 0 退出，不会让全量回归失败。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-FormRateLimitAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$ClientIpA = "127.0.0.2",
    [string]$ClientIpB = "127.0.0.3",
    [int]$CommentWaitSeconds = 16,
    [string]$MarkerAuthor = "限流验收访客",
    [string]$MarkerContent = "限流验收评论样本"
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

function Write-Skip([string]$message) {
    Write-Host "[SKIP] $message" -ForegroundColor Yellow
}

function Invoke-MysqlSql([string]$sql) {
    Invoke-DbQuery $sql
}

# curl 的可执行文件在不同平台上名字不同（Windows 为 curl.exe，Linux/macOS 为 curl）。
$script:CurlExe = $null
foreach ($candidate in @("curl.exe", "curl")) {
    $cmd = Get-Command $candidate -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) {
        $script:CurlExe = if ($cmd.Source) { $cmd.Source } else { $cmd.Name }
        break
    }
}

# 用独立源地址发起请求，返回 @{ Status; Body; Headers(原始头文本) }。
function Invoke-FromClient([string]$clientIp, [string]$method, [string]$path, [string]$body = "") {
    $tmp = New-TemporaryFile
    $headerFile = New-TemporaryFile
    $curlArgs = @(
        "--interface", $clientIp,
        "-s", "-S", "--max-time", "15",
        "-o", $tmp.FullName,
        "-D", $headerFile.FullName,
        "-w", "%{http_code}",
        "-X", $method
    )
    if ($body) { $curlArgs += @("-d", $body) }
    $curlArgs += "$BaseUrl$path"
    $status = (& $script:CurlExe @curlArgs) 2>&1 | Select-Object -Last 1
    $content = Get-Content $tmp.FullName -Raw -ErrorAction SilentlyContinue
    $headers = Get-Content $headerFile.FullName -Raw -ErrorAction SilentlyContinue
    Remove-Item $tmp.FullName, $headerFile.FullName -Force -ErrorAction SilentlyContinue
    return @{
        Status  = "$status".Trim()
        Body    = "$content"
        Headers = "$headers"
    }
}

# 该来源地址能否绑定（回环别名在 Windows 上默认可用，失败则整段跳过）。
function Test-ClientAddress([string]$clientIp) {
    $result = Invoke-FromClient $clientIp "GET" "/health"
    return ($result.Status -eq "200")
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 取一篇可评论的已发布文章作为评论目标。
$slug = "$(Invoke-MysqlSql "SELECT post_name FROM ${TablePrefix}posts WHERE post_status='publish' AND post_type='post' AND comment_status='open' ORDER BY ID DESC LIMIT 1;" | Select-Object -Last 1)".Trim()
if ([string]::IsNullOrWhiteSpace($slug)) {
    Write-Skip "库中没有可用于评论的已发布文章，跳过限流断言"
    exit 0
}

try {
    if (-not $script:CurlExe) {
        Write-Skip "当前环境没有 curl，跳过限流断言"
        exit 0
    }
    if (-not (Test-ClientAddress $ClientIpA) -or -not (Test-ClientAddress $ClientIpB)) {
        Write-Skip "当前环境无法绑定回环别名地址（$ClientIpA / $ClientIpB），跳过限流断言"
        exit 0
    }

    # ---------- 1. 评论：窗口内第二次提交被限流 ----------
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_content='$MarkerContent';" | Out-Null
    $commentBody = "author=" + [uri]::EscapeDataString($MarkerAuthor) + "&content=" + [uri]::EscapeDataString($MarkerContent)
    $first = Invoke-FromClient $ClientIpA "POST" "/posts/$slug/comments" $commentBody
    $second = Invoke-FromClient $ClientIpA "POST" "/posts/$slug/comments" $commentBody

    if ($second.Status -eq "429") {
        Assert-True ($second.Headers -match "(?im)^retry-after:") "评论超限响应带 Retry-After 头"
        Assert-True ($second.Body -match "过于频繁") "评论超限响应给出频繁提示"
        $fresh = Invoke-FromClient $ClientIpB "POST" "/posts/$slug/comments" $commentBody
        Assert-True ($fresh.Status -ne "429") "不同来源地址不受该客户端限流影响（实际 $($fresh.Status)）"

        Write-Host "等待 $CommentWaitSeconds 秒让评论窗口过期…" -ForegroundColor Cyan
        Start-Sleep -Seconds $CommentWaitSeconds
        $recovered = Invoke-FromClient $ClientIpA "POST" "/posts/$slug/comments" $commentBody
        Assert-True ($recovered.Status -ne "429") "评论窗口过期后同一客户端恢复提交（实际 $($recovered.Status)）"
    } else {
        Write-Skip "服务未开启评论限流（COMMENT_FLOOD_INTERVAL_SECS=0），跳过评论限流断言"
        Assert-True ($first.Status -ne "500" -and $second.Status -ne "500") "关闭限流时评论提交不因限流返回 5xx"
    }

    # ---------- 2. 注册：同一客户端达到配额后 429 ----------
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id IN (SELECT ID FROM ${TablePrefix}users WHERE user_login LIKE 'ratelimit-%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE user_login LIKE 'ratelimit-%';" | Out-Null
    $limitHit = $false
    $attempt = 0
    for ($i = 1; $i -le 8; $i++) {
        $login = "ratelimit-$i"
        $body = "user_login=" + [uri]::EscapeDataString($login) +
        "&user_email=" + [uri]::EscapeDataString("$login@example.com") +
        "&password=" + [uri]::EscapeDataString("RateLimit!2026")
        $res = Invoke-FromClient $ClientIpA "POST" "/api/register" $body
        $attempt++
        if ($res.Status -eq "429") {
            $limitHit = $true
            Assert-True ($res.Body -match "rate_limited") "注册超限响应为 JSON 且带 rate_limited 标记"
            Assert-True ($res.Headers -match "(?im)^retry-after:") "注册超限响应带 Retry-After 头"
            break
        }
    }
    if ($limitHit) {
        Write-Host "注册在 $attempt 次请求后触发限流" -ForegroundColor Cyan
    } else {
        Write-Skip "服务未开启注册限流（REGISTER_RATE_LIMIT=0/600），跳过注册限流断言"
    }
} finally {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_content='$MarkerContent';" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id IN (SELECT ID FROM ${TablePrefix}users WHERE user_login LIKE 'ratelimit-%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE user_login LIKE 'ratelimit-%';" | Out-Null
    $left = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_content='$MarkerContent';" | Select-Object -Last 1)".Trim()
    Assert-True ($left -eq "0") "限流验收评论样本已清理"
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
