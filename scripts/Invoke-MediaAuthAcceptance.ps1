<#
.SYNOPSIS
  真实 MySQL 库上的后台鉴权与媒体链路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：后台 API 返回 401 JSON，后台页面 303 跳登录页；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 媒体列表：带会话 GET /admin/api/media 返回 200 与 items；
    4. 媒体上传：生成一张 200x120 PNG，multipart 上传，回读列表确认新附件与缩略图；
    5. 静态访问：上传文件经 /wp-content/uploads/ 可下载；
    6. 清理：删除本次附件记录与 postmeta、物理文件与缩略图，user_pass 写回占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不负责编译、启动服务或重建数据库；只做 HTTP 验收与临时数据清理。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaAuthAcceptance.ps1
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
    # 测试向量口令与原生 bcrypt 哈希（来自 src/password_hash.rs 测试向量，仅本地验收用）
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdAttachmentId = 0
$createdAttachmentFile = ""
$createdThumbnailFile = ""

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

function Get-ResponseHeader($response, [string]$name) {
    $values = $response.Headers.GetValues($name)
    if ($values) { return ($values | Select-Object -First 1) }
    return $null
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
    $anon = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/media"
    Assert-True $false "未登录访问 /admin/api/media 应返回 401，实际 $($anon.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问后台 API 返回 401（实际 $code）"
}

try {
    $anonPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/media" -MaximumRedirection 0
    Assert-True $false "未登录访问 /admin/media 应跳转，实际 $($anonPage.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303 -and $location -eq "/admin/login") "未登录访问后台页面 303 跳 /admin/login（实际 $code -> $location）"
}

try {
    $boundary = [System.Guid]::NewGuid().ToString()
    $anonUp = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -ContentType "multipart/form-data; boundary=$boundary" -Body ""
    Assert-True $false "未登录上传应返回 401，实际 $($anonUp.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录上传接口返回 401（实际 $code）"
}

# 3. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
Write-Host "原 user_pass 已记录：$originalHash"
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

# 4. 登录并保存会话 Cookie
try {
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    $login = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
    Assert-True $false "登录应跳转 /admin/posts，实际 $($login.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
    Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
    Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
    $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
}

# 5. 带会话读取媒体列表（基线）
$list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
Assert-True ($list.count -ge 0) "带会话读取媒体列表返回 200（count=$($list.count)）"
$baselineCount = [int]$list.count

# 6. 生成测试 PNG
$pngPath = Join-Path $env:TEMP "wp-acceptance-upload.png"
Add-Type -AssemblyName System.Drawing
$bitmap = New-Object System.Drawing.Bitmap 200, 120
$graphics = [System.Drawing.Graphics]::FromImage($bitmap)
$graphics.Clear([System.Drawing.Color]::FromArgb(40, 90, 160))
$bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
$graphics.Dispose()
$bitmap.Dispose()

# 7. 上传媒体
$upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
    file = Get-Item $pngPath
    title = "回归临时附件"
    alt = "回归测试替代文本"
}
Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
$createdAttachmentId = [int]$upload.id
$createdAttachmentFile = $upload.item.file_path
Assert-True ($upload.item.mime_type -eq "image/png") "上传返回 MIME 为 image/png"
Assert-True ($upload.item.width -eq 200 -and $upload.item.height -eq 120) "返回尺寸 200x120（实际 $($upload.item.width)x$($upload.item.height)）"

# 8. 回读列表确认新附件存在
$listAfter = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
$newItem = $listAfter.items | Where-Object { $_.id -eq $createdAttachmentId }
Assert-True ($null -ne $newItem) "上传后列表中可查到新附件"
Assert-True ($listAfter.count -eq $baselineCount + 1) "列表计数 +1（基线 $baselineCount，当前 $($listAfter.count)）"
if ($newItem) {
    $createdThumbnailFile = $newItem.thumbnail_file
    Assert-True ($newItem.thumbnail_url -ne $null -or $newItem.thumbnail_file -ne $null) "200x120 大于 150px，已生成 thumbnail 缩略图"
}

# 9. 静态文件可访问
if ($createdAttachmentFile) {
    try {
        $fileUrl = "$BaseUrl/wp-content/uploads/$createdAttachmentFile"
        $fileResp = Invoke-WebRequest -UseBasicParsing $fileUrl
        Assert-True ($fileResp.StatusCode -eq 200) "上传文件经静态路径可下载（$fileUrl）"
    } catch {
        Assert-True $false "静态文件访问失败：$($_.Exception.Message)"
    }
}

# 清理：附件记录、postmeta、物理文件、user_pass 回退
try {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;" | Out-Null
    if ($createdAttachmentFile) {
        $rel = $createdAttachmentFile -replace '/', '\'
        $abs = Join-Path $UploadDir $rel
        if (Test-Path $abs) { Remove-Item $abs -Force }
        if ($createdThumbnailFile) {
            $thumbAbs = Join-Path $UploadDir ($createdThumbnailFile -replace '/', '\')
            if (Test-Path $thumbAbs) { Remove-Item $thumbAbs -Force }
        }
    }
} finally {
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    if (Test-Path $pngPath) { Remove-Item $pngPath -Force -ErrorAction SilentlyContinue }
}

# 10. 清理后列表计数回到基线
$listClean = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
Assert-True ($listClean.count -eq $baselineCount) "清理后列表计数回到基线（$baselineCount）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
