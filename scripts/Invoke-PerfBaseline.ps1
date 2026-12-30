<#
.SYNOPSIS
  本地性能基线采样脚本（可复跑；只读路径不落库，上传路径自清理）。

.DESCRIPTION
  对已启动的服务采样两类路径的延迟分布与并发吞吐：
    - 前台只读：首页列表 `/`、JSON 列表 `/api/posts`、文章详情（slug 自动发现，回退样例 slug）；
    - 后台分页：`/admin/posts`、`/admin/comments?page=1`、`/admin/media?page=1`、`/admin/terms`（登录后采样）；
    - 上传（`-IncludeUpload`）：单次小 PNG 上传计时，结束后经删除 API 清理附件记录与物理文件。

  脚本只做 HTTP 采样，不编译、不起服务、不重建数据库；后台路径失败记告警，不判失败。
  debug 构建 + 小样本数据，数值随机器波动，仅作横向对比基线；不设通过阈值。

  前置：服务已按真实库环境变量或 SQLite 回退启动（默认 http://127.0.0.1:8080）。
  健康检查不通则非零退出。

.PARAMETER BaseUrl
  服务地址，默认 http://127.0.0.1:8080。

.PARAMETER Warmup
  每路径预热请求次数（不计入采样）。

.PARAMETER Rounds
  每路径串行采样轮数。

.PARAMETER Concurrency
  并发吞吐轮次的并发任务数。

.PARAMETER IncludeUpload
  是否采样单次上传路径并在结束后清理；默认关闭，保持纯只读。

.EXAMPLE
  pwsh -File scripts/Invoke-PerfBaseline.ps1
  pwsh -File scripts/Invoke-PerfBaseline.ps1 -Rounds 30 -Concurrency 6 -IncludeUpload
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [int]$Warmup = 3,
    [int]$Rounds = 20,
    [int]$Concurrency = 4,
    [switch]$IncludeUpload,
    [string]$AdminLogin = "admin",
    [string]$AdminPassword = "WpTest!2026"
)

$ErrorActionPreference = "Stop"
$alerts = New-Object System.Collections.Generic.List[string]

# 健康检查：服务不通直接非零退出。
try {
    Invoke-WebRequest -Uri "$BaseUrl/health" -UseBasicParsing -TimeoutSec 5 | Out-Null
} catch {
    Write-Host "[FAIL] 服务未响应：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

# 登录拿会话 Cookie；失败则后台路径跳过并记告警，不阻断只读基线。
$sessionCookie = $null
try {
    $loginBody = "username=" + [uri]::EscapeDataString($AdminLogin) + "&password=" + [uri]::EscapeDataString($AdminPassword)
    $loginResp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
        -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
    $setCookie = $loginResp.Headers["Set-Cookie"]
    if ($setCookie) { $sessionCookie = ($setCookie | Select-Object -First 1) -split ";" | Select-Object -First 1 }
} catch {
    try {
        $resp = $_.Exception.Response
        if ($resp -and $resp.Headers -and $resp.Headers.Contains("Set-Cookie")) {
            $setCookie = $resp.Headers.GetValues("Set-Cookie")
            $sessionCookie = ($setCookie | Select-Object -First 1) -split ";" | Select-Object -First 1
        }
    } catch { }
}
if (-not $sessionCookie) {
    $alerts.Add("后台登录失败，后台分页路径跳过采样")
    Write-Host "[WARN] 后台登录失败，后台路径跳过" -ForegroundColor Yellow
}

# 发现文章详情 slug：取 `/api/posts` 首篇；取不到再回退样例 slug。
$detailPath = "/api/posts/hello-wordpress-rust"
try {
    $list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/api/posts" -TimeoutSec 5
    if ($list.posts -and $list.posts.Count -gt 0 -and $list.posts[0].slug) {
        $detailPath = "/api/posts/" + $list.posts[0].slug
    }
} catch {
    $alerts.Add("详情 slug 发现失败，使用回退 $detailPath")
}

# 路径清单：Auth=public/admin。
$paths = @(
    [pscustomobject]@{ Path = "/"; Auth = "public" },
    [pscustomobject]@{ Path = "/api/posts"; Auth = "public" },
    [pscustomobject]@{ Path = $detailPath; Auth = "public" },
    [pscustomobject]@{ Path = "/admin/posts"; Auth = "admin" },
    [pscustomobject]@{ Path = "/admin/comments?page=1"; Auth = "admin" },
    [pscustomobject]@{ Path = "/admin/media?page=1"; Auth = "admin" },
    [pscustomobject]@{ Path = "/admin/terms"; Auth = "admin" }
)

function New-SampleClient([string]$cookie) {
    $handler = New-Object System.Net.Http.HttpClientHandler
    $client = New-Object System.Net.Http.HttpClient($handler)
    $client.Timeout = [TimeSpan]::FromSeconds(10)
    if ($cookie) { $client.DefaultRequestHeaders.Add("Cookie", $cookie) }
    return [pscustomobject]@{ Client = $client; Handler = $handler }
}

$publicClient = New-SampleClient $null
$adminClient = New-SampleClient $sessionCookie

function Send-Sample($client, [string]$path) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $resp = $client.GetAsync("$BaseUrl$path").GetAwaiter().GetResult()
    $sw.Stop()
    $code = [int]$resp.StatusCode
    $resp.Dispose()
    return [pscustomobject]@{ Status = $code; Ms = $sw.Elapsed.TotalMilliseconds }
}

function Get-Percentile([double[]]$sorted, [double]$percentile) {
    if ($sorted.Count -eq 0) { return 0.0 }
    $idx = [Math]::Ceiling($percentile / 100 * $sorted.Count) - 1
    $idx = [Math]::Max(0, [Math]::Min($idx, $sorted.Count - 1))
    return [double]$sorted[$idx]
}

# 预热（不采样）。
foreach ($entry in $paths) {
    $client = if ($entry.Auth -eq "admin") { $adminClient.Client } else { $publicClient.Client }
    if ($entry.Auth -eq "admin" -and -not $sessionCookie) { continue }
    for ($i = 0; $i -lt $Warmup; $i++) {
        try { Send-Sample $client $entry.Path | Out-Null } catch { }
    }
}

# 串行采样，按路径收集延迟与状态。
$byPath = [ordered]@{}
foreach ($entry in $paths) {
    $latencies = New-Object System.Collections.Generic.List[double]
    $errors = 0
    $client = if ($entry.Auth -eq "admin") { $adminClient.Client } else { $publicClient.Client }
    if ($entry.Auth -eq "admin" -and -not $sessionCookie) {
        $byPath[$entry.Path] = [pscustomobject]@{ Latencies = @(); Errors = 0; Skipped = $true }
        continue
    }
    for ($i = 0; $i -lt $Rounds; $i++) {
        try {
            $sample = Send-Sample $client $entry.Path
            $latencies.Add($sample.Ms)
            if ($sample.Status -lt 200 -or $sample.Status -ge 400) {
                $errors++
                $alerts.Add("$($entry.Path) 返回 $($sample.Status)")
            }
        } catch {
            $errors++
            $alerts.Add("$($entry.Path) 请求异常：$($_.Exception.Message)")
        }
    }
    $byPath[$entry.Path] = [pscustomobject]@{ Latencies = $latencies.ToArray(); Errors = $errors; Skipped = $false }
}

Write-Host "`n==> 串行采样延迟（ms，Rounds=$Rounds，Warmup=$Warmup）" -ForegroundColor Cyan
foreach ($entry in $paths) {
    $row = $byPath[$entry.Path]
    if ($row.Skipped) {
        Write-Host ("{0,-34} {1,-6} 跳过（未登录）" -f $entry.Path, $entry.Auth)
        continue
    }
    $latencies = $row.Latencies | Sort-Object
    if ($latencies.Count -eq 0) { continue }
    $mean = ($latencies | Measure-Object -Average).Average
    $p50 = Get-Percentile $latencies 50
    $p95 = Get-Percentile $latencies 95
    Write-Host ("{0,-34} {1,-6} n={2} min={3,7:F1} avg={4,7:F1} p50={5,7:F1} p95={6,7:F1} max={7,7:F1} err={8}" -f `
        $entry.Path, $entry.Auth, $latencies.Count, $latencies[0], $mean, $p50, $p95, `
        $latencies[$latencies.Count - 1], $row.Errors)
}

# 并发吞吐：Concurrency 个 worker 各跑一轮全部可采样路径。
$readPaths = @($paths | Where-Object { -not ($_.Auth -eq "admin" -and -not $sessionCookie) })
Write-Host "`n==> 并发吞吐（Concurrency=$Concurrency，每 worker 一轮 $($readPaths.Count) 条只读路径）" -ForegroundColor Cyan
$concurrentStart = [System.Diagnostics.Stopwatch]::StartNew()
$workerTimes = 1..$Concurrency | ForEach-Object -Parallel {
    $workerBase = $using:BaseUrl
    $workerCookie = $using:sessionCookie
    $workerPaths = $using:readPaths
    $workerSw = [System.Diagnostics.Stopwatch]::StartNew()
    $workerHandler = New-Object System.Net.Http.HttpClientHandler
    $workerClient = New-Object System.Net.Http.HttpClient($workerHandler)
    $workerClient.Timeout = [TimeSpan]::FromSeconds(10)
    if ($workerCookie) { $workerClient.DefaultRequestHeaders.Add("Cookie", $workerCookie) }
    foreach ($p in $workerPaths) {
        try {
            $workerResp = $workerClient.GetAsync("$workerBase$($p.Path)").GetAwaiter().GetResult()
            $workerResp.Dispose()
        } catch { }
    }
    $workerClient.Dispose()
    $workerHandler.Dispose()
    $workerSw.Stop()
    $workerSw.Elapsed.TotalMilliseconds
} -ThrottleLimit $Concurrency
$concurrentStart.Stop()

$totalRequests = $Concurrency * $readPaths.Count
$qps = if ($concurrentStart.Elapsed.TotalSeconds -gt 0) {
    $totalRequests / $concurrentStart.Elapsed.TotalSeconds
} else { 0 }
Write-Host ("并发请求 {0} 次，总耗时 {1} ms，近似吞吐 {2} req/s" -f `
    $totalRequests, $concurrentStart.Elapsed.TotalMilliseconds, [Math]::Round($qps, 1))

# 上传路径（可选）：单次计时，结束经删除 API 清理。
if ($IncludeUpload) {
    Write-Host "`n==> 上传路径采样（单次，结束后清理）" -ForegroundColor Cyan
    if (-not $sessionCookie) {
        $alerts.Add("未登录，上传路径跳过")
        Write-Host "[WARN] 未登录，上传跳过" -ForegroundColor Yellow
    } else {
        Add-Type -AssemblyName System.Drawing
        $pngPath = Join-Path $env:TEMP "wp-perf-upload.png"
        $bitmap = New-Object System.Drawing.Bitmap 200, 120
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $graphics.Clear([System.Drawing.Color]::FromArgb(40, 90, 160))
        $bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
        $graphics.Dispose()
        $bitmap.Dispose()

        $uploadId = 0
        try {
            $upSw = [System.Diagnostics.Stopwatch]::StartNew()
            $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" `
                -Headers @{ Cookie = $sessionCookie } -Form @{
                    file  = Get-Item $pngPath
                    title = "压测临时附件"
                    alt   = "压测替代文本"
                }
            $upSw.Stop()
            $uploadId = [int]$upload.id
            Write-Host ("上传 1 次，耗时 {0:F1} ms，附件 id={1}" -f $upSw.Elapsed.TotalMilliseconds, $uploadId)
        } catch {
            $alerts.Add("上传采样失败：$($_.Exception.Message)")
            Write-Host "[WARN] 上传失败：$($_.Exception.Message)" -ForegroundColor Yellow
        } finally {
            if ($uploadId -gt 0) {
                try {
                    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$uploadId/delete" `
                        -Headers @{ Cookie = $sessionCookie } | Out-Null
                    Write-Host "临时附件 $uploadId 已经删除 API 清理"
                } catch {
                    $alerts.Add("临时附件 $uploadId 清理失败：$($_.Exception.Message)")
                }
            }
            if (Test-Path $pngPath) { Remove-Item $pngPath -Force -ErrorAction SilentlyContinue }
        }
    }
}

$publicClient.Client.Dispose()
$publicClient.Handler.Dispose()
$adminClient.Client.Dispose()
$adminClient.Handler.Dispose()

if ($alerts.Count -gt 0) {
    Write-Host "`n告警（不判失败）：" -ForegroundColor Yellow
    $alerts | ForEach-Object { Write-Host " - $_" -ForegroundColor Yellow }
}

Write-Host "`n基线采样完成。" -ForegroundColor Green
exit 0
