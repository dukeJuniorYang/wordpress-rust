<#
.SYNOPSIS
  持续加压压测脚本（release/高并发观测连接池等待与吞吐上限）。

.DESCRIPTION
  与 `Invoke-PerfBaseline.ps1` 的单波次并发不同：本脚本让 N 个 worker 在固定时长内持续轮询
  前台只读路径（首页列表、JSON 列表、文章详情），收集状态码与延迟分布，用于观察：
    - 吞吐是否随并发抬升而进入平台期（池耗尽 / CPU 饱和）；
    - 是否出现 5xx、超时或获取连接错误（池等待超过 acquire 超时）。

  脚本只做 HTTP 采样，不编译、不起服务、不落库；后台路径不纳入加压范围。
  数值随机器与负载波动，仅作横向对照，不作为发布 SLA。

.PARAMETER BaseUrl
  服务地址，默认 http://127.0.0.1:8080。

.PARAMETER Concurrency
  并发 worker 数，默认 8。

.PARAMETER DurationSec
  测量持续时长（秒），默认 20。

.PARAMETER WarmupSec
  预热时长（秒，不计入结果），默认 3。

.PARAMETER RequestTimeoutSec
  单次请求超时（秒），默认 10。

.EXAMPLE
  pwsh -File scripts/Invoke-PerfStress.ps1
  pwsh -File scripts/Invoke-PerfStress.ps1 -Concurrency 12 -DurationSec 30
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [int]$Concurrency = 8,
    [int]$DurationSec = 20,
    [int]$WarmupSec = 3,
    [int]$RequestTimeoutSec = 10
)

$ErrorActionPreference = "Stop"

# 健康检查不通直接退出。
try {
    Invoke-WebRequest -Uri "$BaseUrl/health" -UseBasicParsing -TimeoutSec 5 | Out-Null
} catch {
    Write-Host "[FAIL] 服务未响应：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

# 发现详情 slug：取 /api/posts 首篇。
$detailPath = "/api/posts/hello-wordpress-rust"
try {
    $list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/api/posts" -TimeoutSec 5
    if ($list.posts -and $list.posts.Count -gt 0 -and $list.posts[0].slug) {
        $detailPath = "/api/posts/" + $list.posts[0].slug
    }
} catch {
    Write-Host "[WARN] 详情 slug 发现失败，使用回退 $detailPath" -ForegroundColor Yellow
}

$paths = @("/", "/api/posts", $detailPath)
$pathCount = $paths.Count

$deadline = (Get-Date).AddSeconds($DurationSec)
$warmupDeadline = (Get-Date).AddSeconds($WarmupSec)

# 线程安全结果收集：每条 = "status|ms"。
$results = [System.Collections.ArrayList]::Synchronized([System.Collections.ArrayList]::new())

function Get-Percentile([double[]]$sorted, [double]$percentile) {
    if ($sorted.Count -eq 0) { return 0.0 }
    $idx = [Math]::Ceiling($percentile / 100 * $sorted.Count) - 1
    $idx = [Math]::Max(0, [Math]::Min($idx, $sorted.Count - 1))
    return [double]$sorted[$idx]
}

Write-Host "==> 持续加压：并发 $Concurrency，预热 $WarmupSec s，测量 $DurationSec s，路径 $pathCount 条" -ForegroundColor Cyan

$warmupStart = Get-Date
$workerTimes = 1..$Concurrency | ForEach-Object -Parallel {
    $workerBase = $using:BaseUrl
    $workerPaths = $using:paths
    $workerDeadline = $using:deadline
    $workerWarmup = $using:warmupDeadline
    $workerTimeout = $using:RequestTimeoutSec
    $workerResults = $using:results
    $workerIndex = $_

    $handler = New-Object System.Net.Http.HttpClientHandler
    $client = New-Object System.Net.Http.HttpClient($handler)
    $client.Timeout = [TimeSpan]::FromSeconds($workerTimeout)

    $round = 0
    while ((Get-Date) -lt $workerDeadline) {
        $path = $workerPaths[$round % $workerPaths.Count]
        $round++
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        try {
            $resp = $client.GetAsync("$workerBase$path").GetAwaiter().GetResult()
            $sw.Stop()
            $code = [int]$resp.StatusCode
            $resp.Dispose()
            if ((Get-Date) -ge $workerWarmup) {
                [void]$workerResults.Add("$code|$($sw.Elapsed.TotalMilliseconds)")
            }
        } catch {
            $sw.Stop()
            if ((Get-Date) -ge $workerWarmup) {
                [void]$workerResults.Add("0|$($sw.Elapsed.TotalMilliseconds)")
            }
        }
    }

    $client.Dispose()
    $handler.Dispose()
}

# 汇总结果。
$statuses = @{}
$latencies = New-Object System.Collections.Generic.List[double]
$errors = 0
$serverErrors = 0
foreach ($entry in $results) {
    $parts = $entry.Split("|")
    $code = [int]$parts[0]
    $ms = [double]$parts[1]
    if (-not $statuses.ContainsKey($code)) { $statuses[$code] = 0 }
    $statuses[$code]++
    if ($code -ge 500) { $serverErrors++ }
    if ($code -eq 0 -or $code -ge 400) { $errors++ }
    $latencies.Add($ms)
}

$total = $latencies.Count
if ($total -eq 0) {
    Write-Host "[FAIL] 测量期内无请求完成" -ForegroundColor Red
    exit 1
}

$sorted = $latencies | Sort-Object
$mean = ($sorted | Measure-Object -Average).Average
$p50 = Get-Percentile $sorted 50
$p95 = Get-Percentile $sorted 95
$p99 = Get-Percentile $sorted 99
$throughput = [Math]::Round($total / $DurationSec, 1)

Write-Host "`n==> 结果（并发 $Concurrency，测量 $DurationSec s）" -ForegroundColor Cyan
Write-Host ("总请求 {0}，近似吞吐 {1} req/s" -f $total, $throughput)
Write-Host ("延迟 ms：min={0:F1} avg={1:F1} p50={2:F1} p95={3:F1} p99={4:F1} max={5:F1}" -f `
    $sorted[0], $mean, $p50, $p95, $p99, $sorted[$sorted.Count - 1])

Write-Host "状态码分布：" -ForegroundColor Cyan
foreach ($code in ($statuses.Keys | Sort-Object)) {
    Write-Host ("  {0,-6} {1}" -f $code, $statuses[$code])
}
Write-Host ("4xx/异常 {0}，5xx {1}" -f $errors, $serverErrors)

if ($serverErrors -gt 0 -or $errors -gt 0) {
    Write-Host "`n[WARN] 出现非 2xx 请求，需结合服务日志确认是否为池等待超时或后端错误" -ForegroundColor Yellow
}

Write-Host "`n压测完成。" -ForegroundColor Green
exit 0
