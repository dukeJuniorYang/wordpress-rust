<#
.SYNOPSIS
  本地只读性能基线采样脚本（可复跑，不落库、不写文件）。

.DESCRIPTION
  对已启动的服务打一组只读路径，统计每条路径的延迟分布（最小 / 平均 / P50 / P95 / 最大），
  并跑一轮并发请求测量总耗时。脚本只做 HTTP 采样，不编译、不起服务、不重建数据库，
  也不写任何业务数据；不设通过阈值（debug 构建数值随机器波动，仅作横向对比基线）。

  前置：服务已按真实库环境变量或 SQLite 回退启动（默认 http://127.0.0.1:8080）。
  健康检查不通则非零退出；只读路径出现非 2xx/3xx 记为告警，不判失败。

.PARAMETER BaseUrl
  服务地址，默认 http://127.0.0.1:8080。

.PARAMETER Warmup
  每路径预热请求次数（不计入采样）。

.PARAMETER Rounds
  每路径串行采样轮数。

.PARAMETER Concurrency
  并发吞吐轮次的并发任务数。

.EXAMPLE
  pwsh -File scripts/Invoke-PerfBaseline.ps1
  pwsh -File scripts/Invoke-PerfBaseline.ps1 -Rounds 30 -Concurrency 6
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [int]$Warmup = 3,
    [int]$Rounds = 20,
    [int]$Concurrency = 4
)

$ErrorActionPreference = "Stop"

$paths = @(
    "/health",
    "/",
    "/api/posts",
    "/api/posts/hello-wordpress-rust",
    "/api/distribution"
)

# 健康检查：服务不通直接非零退出。
try {
    Invoke-WebRequest -Uri "$BaseUrl/health" -UseBasicParsing -TimeoutSec 5 | Out-Null
} catch {
    Write-Host "[FAIL] 服务未响应：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

$handler = New-Object System.Net.Http.HttpClientHandler
$client = New-Object System.Net.Http.HttpClient($handler)
$client.Timeout = [TimeSpan]::FromSeconds(10)

function Send-Sample([string]$path) {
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
foreach ($path in $paths) {
    for ($i = 0; $i -lt $Warmup; $i++) {
        try { Send-Sample $path | Out-Null } catch { }
    }
}

# 串行采样，按路径收集延迟。
$byPath = [ordered]@{}
$alerts = New-Object System.Collections.Generic.List[string]
foreach ($path in $paths) {
    $latencies = New-Object System.Collections.Generic.List[double]
    for ($i = 0; $i -lt $Rounds; $i++) {
        try {
            $sample = Send-Sample $path
            $latencies.Add($sample.Ms)
            if ($sample.Status -lt 200 -or $sample.Status -ge 400) {
                $alerts.Add("$path 返回 $($sample.Status)")
            }
        } catch {
            $alerts.Add("$path 请求异常：$($_.Exception.Message)")
        }
    }
    $byPath[$path] = $latencies.ToArray()
}

Write-Host "`n==> 串行采样延迟（ms，Rounds=$Rounds，Warmup=$Warmup）" -ForegroundColor Cyan
foreach ($path in $paths) {
    $latencies = $byPath[$path] | Sort-Object
    if ($latencies.Count -eq 0) { continue }
    $mean = ($latencies | Measure-Object -Average).Average
    $min = $latencies[0]
    $max = $latencies[$latencies.Count - 1]
    $p50 = Get-Percentile $latencies 50
    $p95 = Get-Percentile $latencies 95
    Write-Host ("{0,-32} min={1,7:F1}  avg={2,7:F1}  p50={3,7:F1}  p95={4,7:F1}  max={5,7:F1}" -f `
        $path, $min, $mean, $p50, $p95, $max)
}

# 并发吞吐：Concurrency 个 worker 并行，每个 worker 依次请求全部路径。
Write-Host "`n==> 并发吞吐（Concurrency=$Concurrency，每 worker 一轮全部路径）" -ForegroundColor Cyan
$concurrentStart = [System.Diagnostics.Stopwatch]::StartNew()
$workerTimes = 1..$Concurrency | ForEach-Object -Parallel {
    $workerBase = $using:BaseUrl
    $workerPaths = $using:paths
    $workerSw = [System.Diagnostics.Stopwatch]::StartNew()
    $workerHandler = New-Object System.Net.Http.HttpClientHandler
    $workerClient = New-Object System.Net.Http.HttpClient($workerHandler)
    $workerClient.Timeout = [TimeSpan]::FromSeconds(10)
    foreach ($p in $workerPaths) {
        try {
            $workerResp = $workerClient.GetAsync("$workerBase$p").GetAwaiter().GetResult()
            $workerResp.Dispose()
        } catch { }
    }
    $workerClient.Dispose()
    $workerHandler.Dispose()
    $workerSw.Stop()
    $workerSw.Elapsed.TotalMilliseconds
} -ThrottleLimit $Concurrency
$concurrentStart.Stop()

$totalRequests = $Concurrency * $paths.Count
$qps = if ($concurrentStart.Elapsed.TotalSeconds -gt 0) {
    $totalRequests / $concurrentStart.Elapsed.TotalSeconds
} else { 0 }
Write-Host ("并发请求 {0} 次，总耗时 {1} ms，近似吞吐 {2} req/s" -f `
    $totalRequests, $concurrentStart.Elapsed.TotalMilliseconds, [Math]::Round($qps, 1))

if ($alerts.Count -gt 0) {
    Write-Host "`n告警（不判失败）：" -ForegroundColor Yellow
    $alerts | ForEach-Object { Write-Host " - $_" -ForegroundColor Yellow }
}

$client.Dispose()
$handler.Dispose()
Write-Host "`n基线采样完成。" -ForegroundColor Green
exit 0
