<#
.SYNOPSIS
  真实 MySQL 库上的媒体多尺寸缩略图（thumbnail / medium / large）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 上传一张 1600×1000 大图；
    3. 库内 `_wp_attachment_metadata` 的 sizes 同时含 thumbnail / medium / large；
    4. medium 宽高 ≤300、large 宽高 ≤1024，且均小于原图；派生物理文件存在；
    5. 清理临时附件记录、postmeta、原图与全部派生文件，user_pass 回退基线。

  口径：medium / large 保持比例 fit 到边界内、不放大原图；原图未超边界时不落第二档文件。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaSizesAcceptance.ps1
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
$derivedFiles = New-Object System.Collections.Generic.List[string]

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

function Get-MetadataJson([int64]$postId) {
    $line = Invoke-MysqlSql "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$postId AND meta_key='_wp_attachment_metadata' LIMIT 1;"
    ($line | Select-Object -Last 1).Trim()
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

# 2. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$pngPath = Join-Path $env:TEMP "wp-media-sizes.png"
try {
    # 3. 登录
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

    # 4. 生成 1600×1000 大图 PNG
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 1600, 1000
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb(60, 80, 120))
    $bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()

    # 5. 上传大图
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "多尺寸回归大图"
        alt   = "多尺寸替代文本"
        file  = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    Assert-True ($upload.item.width -eq 1600 -and $upload.item.height -eq 1000) "原图尺寸 1600×1000（实际 $($upload.item.width)×$($upload.item.height)）"

    # 6. 解析库内 metadata，核验三档派生尺寸
    $metaRaw = Get-MetadataJson $createdAttachmentId
    Assert-True (-not [string]::IsNullOrEmpty($metaRaw)) "库内写入 _wp_attachment_metadata"
    $meta = $metaRaw | ConvertFrom-Json
    $sizes = $meta.sizes
    Assert-True ($null -ne $sizes.thumbnail) "含 thumbnail 档"
    Assert-True ($null -ne $sizes.medium) "含 medium 档"
    Assert-True ($null -ne $sizes.large) "含 large 档"

    if ($sizes.medium) {
        Assert-True ([int]$sizes.medium.width -le 300 -and [int]$sizes.medium.height -le 300) "medium 宽高 ≤300（实际 $($sizes.medium.width)×$($sizes.medium.height)）"
        Assert-True ([int]$sizes.medium.width -lt 1600) "medium 小于原图宽度"
        $derivedFiles.Add($sizes.medium.file)
    }
    if ($sizes.large) {
        Assert-True ([int]$sizes.large.width -le 1024 -and [int]$sizes.large.height -le 1024) "large 宽高 ≤1024（实际 $($sizes.large.width)×$($sizes.large.height)）"
        Assert-True ([int]$sizes.large.width -lt 1600) "large 小于原图宽度"
        $derivedFiles.Add($sizes.large.file)
    }
    if ($sizes.thumbnail) {
        $derivedFiles.Add($sizes.thumbnail.file)
    }

    # 7. 派生物理文件存在
    $fileDir = Split-Path $createdAttachmentFile -Parent
    foreach ($derived in $derivedFiles) {
        $rel = Join-Path $fileDir $derived
        $abs = Join-Path $UploadDir ($rel -replace '/', '\')
        Assert-True (Test-Path $abs) "派生文件存在：$derived"
    }
} finally {
    # 8. 清理临时附件记录、postmeta、原图与派生文件，回退 user_pass。
    if ($createdAttachmentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;" | Out-Null
    }
    if ($createdAttachmentFile) {
        $origAbs = Join-Path $UploadDir ($createdAttachmentFile -replace '/', '\')
        if (Test-Path $origAbs) { Remove-Item $origAbs -Force }
    }
    foreach ($derived in $derivedFiles) {
        $fileDir = Split-Path $createdAttachmentFile -Parent
        $rel = Join-Path $fileDir $derived
        $abs = Join-Path $UploadDir ($rel -replace '/', '\')
        if (Test-Path $abs) { Remove-Item $abs -Force }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    if (Test-Path $pngPath) { Remove-Item $pngPath -Force -ErrorAction SilentlyContinue }
}

# 9. 基线回退核验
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
