<#
.SYNOPSIS
  真实 MySQL 库上的 LIKE 关键词通配符字面量转义回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 #79：后台文章搜索、媒体列表关键词筛选中的 `%`、`_` 必须按字面量匹配，
  不得被解释为 LIKE 通配符。在真实 MySQL 8.4 库上验证 ESCAPE 子句双侧可用：
    1. 未登录媒体列表接口返回 401；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 上传两张临时附件：
       - target：标题含下划线 `alpha_beta` 与百分号 `50%` 字面量；
       - decoy：标题构造通配陷阱 `alphaxbeta`、`50 无关对照`；
    4. 按下划线关键词 `alpha_beta` 筛选：应命中 target，不应误命中 decoy
       （若 `_` 被当通配符，`_` 会匹配 `x`，decoy 即被误命中）；
    5. 按百分号关键词 `50%` 筛选：应命中 target，不应误命中 decoy
       （若 `%` 被当通配符，`50%` 会匹配 `50 无关对照`）；
    6. 清理：两张临时附件记录、postmeta 与物理文件/缩略图，user_pass 写回占位符基线。

  口径：本脚本只验证关键词字面量匹配行为；不改动既有业务口径与响应文案。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-LikeEscapeAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$UploadDir = (Join-Path $PSScriptRoot "..\uploads"),
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$createdAttachmentIds = New-Object System.Collections.Generic.List[int64]
$createdAttachmentFiles = @()
$createdThumbnailFiles = @()
$pngPaths = @()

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
    $values = $response.Headers.GetValues($name)
    if ($values) { return ($values | Select-Object -First 1) }
    return $null
}

function Get-MediaList([string]$query) {
    $url = "$BaseUrl/admin/api/media"
    if ($query) { $url = "$url`?q=" + [uri]::EscapeDataString($query) }
    Invoke-RestMethod -UseBasicParsing $url -Headers @{ Cookie = $sessionCookie }
}

function New-TestPng([string]$name) {
    $path = Join-Path $env:TEMP $name
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 200, 120
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb(70, 100, 160))
    $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()
    $script:pngPaths += $path
    return $path
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录拦截
try {
    Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media?q=" | Out-Null
    Assert-True $false "未登录媒体列表应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录媒体列表接口返回 401（实际 $code）"
}

# 3. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 4. 登录
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 5. 上传 target 附件（标题含 `_` 与 `%` 字面量）
    $targetPng = New-TestPng "wp-like-escape-target.png"
    $targetUpload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "转义回归 alpha_beta 50% 文档"
        alt   = "转义回归目标附件"
        file  = Get-Item $targetPng
    }
    Assert-True ($targetUpload.id -gt 0) "target 附件上传成功（id=$($targetUpload.id)）"
    $targetId = [int64]$targetUpload.id
    $createdAttachmentIds.Add($targetId)
    $createdAttachmentFiles += $targetUpload.item.file_path
    if ($targetUpload.item.thumbnail_file) { $createdThumbnailFiles += $targetUpload.item.thumbnail_file }

    # 6. 上传 decoy 附件（通配陷阱标题）
    $decoyPng = New-TestPng "wp-like-escape-decoy.png"
    $decoyUpload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "转义回归 alphaxbeta 50 无关对照"
        alt   = "转义回归诱饵附件"
        file  = Get-Item $decoyPng
    }
    Assert-True ($decoyUpload.id -gt 0) "decoy 附件上传成功（id=$($decoyUpload.id)）"
    $decoyId = [int64]$decoyUpload.id
    $createdAttachmentIds.Add($decoyId)
    $createdAttachmentFiles += $decoyUpload.item.file_path
    if ($decoyUpload.item.thumbnail_file) { $createdThumbnailFiles += $decoyUpload.item.thumbnail_file }

    # 7. 下划线关键词 `alpha_beta`：命中 target，不误命中 decoy
    $byUnderscore = Get-MediaList "alpha_beta"
    $targetHit = $byUnderscore.items | Where-Object { $_.id -eq $targetId }
    $decoyHit = $byUnderscore.items | Where-Object { $_.id -eq $decoyId }
    Assert-True ($null -ne $targetHit) "下划线关键词 alpha_beta 命中 target 附件"
    Assert-True ($null -eq $decoyHit) "下划线按字面量匹配，未误命中 decoy 诱饵"

    # 8. 百分号关键词 `50%`：命中 target，不误命中 decoy
    $byPercent = Get-MediaList "50%"
    $targetHitPct = $byPercent.items | Where-Object { $_.id -eq $targetId }
    $decoyHitPct = $byPercent.items | Where-Object { $_.id -eq $decoyId }
    Assert-True ($null -ne $targetHitPct) "百分号关键词 50% 命中 target 附件"
    Assert-True ($null -eq $decoyHitPct) "百分号按字面量匹配，未误命中 decoy 诱饵"

    # 9. 清理：删除两张临时附件
    foreach ($id in $createdAttachmentIds) {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$id/delete" -Headers @{ Cookie = $sessionCookie } | Out-Null
    }
} finally {
    # 10. 清理物理文件与缩略图，回退 user_pass。
    foreach ($rel in $createdAttachmentFiles) {
        if ($rel) {
            $abs = Join-Path $UploadDir ($rel -replace '/', '\')
            if (Test-Path $abs) { Remove-Item $abs -Force }
        }
    }
    foreach ($rel in $createdThumbnailFiles) {
        if ($rel) {
            $thumbAbs = Join-Path $UploadDir ($rel -replace '/', '\')
            if (Test-Path $thumbAbs) { Remove-Item $thumbAbs -Force }
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    foreach ($png in $pngPaths) {
        if ($png -and (Test-Path $png)) { Remove-Item $png -Force -ErrorAction SilentlyContinue }
    }
}

# 11. 基线回退核验：临时附件记录不应残留
foreach ($id in $createdAttachmentIds) {
    $residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$id;"
    Assert-True ($residual -eq 0) "临时附件 $id 记录无残留"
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
