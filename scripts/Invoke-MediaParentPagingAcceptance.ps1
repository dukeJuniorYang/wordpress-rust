<#
.SYNOPSIS
  真实 MySQL 库上的附件归属 post_parent 挂载与媒体列表分页回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 媒体列表 API 返回分页字段 total / page / per_page / total_pages；
    3. 上传附件带归属文章 ID（parent_id），回读附件 parent_id 与基线文章一致；
    4. 上传附件挂到不存在的文章 ID 返回 400，不落库；
    5. 上传后总数 = 基线 +1；清理临时附件记录、postmeta 与物理文件，user_pass 回退基线。

  口径：parent_id=0 表示无归属；>0 必须指向存在的 posts 行（文章/页面均可）。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaParentPagingAcceptance.ps1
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

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线：一篇可归属的已发布文章 + 基线附件总数
$parentPostId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='publish' ORDER BY ID LIMIT 1;"
Assert-True ($parentPostId -gt 0) "基线存在可归属的已发布文章（id=$parentPostId）"

# 3. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$pngPath = Join-Path $env:TEMP "wp-media-parent-paging.png"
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

    # 5. 基线列表分页字段
    $baselineList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
    $baselineTotal = [int64]$baselineList.total
    Assert-True ($baselineList.page -eq 1) "基线列表 page=1（实际 $($baselineList.page)）"
    Assert-True ($baselineList.per_page -eq 10) "基线列表 per_page=10（实际 $($baselineList.per_page)）"
    Assert-True ($baselineList.total_pages -ge 1) "基线列表 total_pages>=1（实际 $($baselineList.total_pages)）"
    Assert-True ($baselineList.count -eq $baselineTotal) "列表 count 与 total 一致（$baselineTotal）"

    # 6. 生成测试 PNG
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 200, 120
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb(80, 120, 70))
    $bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()

    # 7. 上传归属到基线文章的附件
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title     = "归属分页回归附件"
        alt       = "归属回归替代文本"
        parent_id = "$parentPostId"
        file      = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    $createdThumbnailFile = $upload.item.thumbnail_file
    Assert-True ($upload.item.parent_id -eq $parentPostId) "回读附件 parent_id=$parentPostId（实际 $($upload.item.parent_id)）"

    # 8. 列表筛选回读归属一致，总数 +1
    $filterUrl = "$BaseUrl/admin/api/media?q=" + [uri]::EscapeDataString("归属分页回归附件")
    $afterList = Invoke-RestMethod -UseBasicParsing $filterUrl -Headers @{ Cookie = $sessionCookie }
    $parentHit = $afterList.items | Where-Object { $_.id -eq $createdAttachmentId }
    Assert-True ($null -ne $parentHit) "筛选列表可查到归属附件"
    if ($parentHit) {
        Assert-True ($parentHit.parent_id -eq $parentPostId) "列表中归属文章 ID 一致"
    }
    $allAfter = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($allAfter.total -eq $baselineTotal + 1) "上传后总数 = 基线 +1（基线 $baselineTotal，当前 $($allAfter.total)）"

    # 9. 挂到不存在文章应返回 400，不落库
    $badOk = $false
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
            title     = "非法归属附件"
            parent_id = "999999"
            file      = Get-Item $pngPath
        } | Out-Null
        $badOk = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "归属文章不存在返回 400（实际 $code）"
    }
    Assert-True (-not $badOk) "非法归属附件不应写入成功"
} finally {
    # 10. 清理临时附件记录、postmeta 与物理文件，回退 user_pass。
    if ($createdAttachmentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;" | Out-Null
    }
    if ($createdAttachmentFile) {
        $rel = $createdAttachmentFile -replace '/', '\'
        $abs = Join-Path $UploadDir $rel
        if (Test-Path $abs) { Remove-Item $abs -Force }
        if ($createdThumbnailFile) {
            $thumbAbs = Join-Path $UploadDir ($createdThumbnailFile -replace '/', '\')
            if (Test-Path $thumbAbs) { Remove-Item $thumbAbs -Force }
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    if (Test-Path $pngPath) { Remove-Item $pngPath -Force -ErrorAction SilentlyContinue }
}

# 11. 基线回退核验
$residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$createdAttachmentId;"
Assert-True ($residual -eq 0) "临时附件记录无残留"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
