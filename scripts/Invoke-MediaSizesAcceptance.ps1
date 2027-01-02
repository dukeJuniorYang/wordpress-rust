<#
.SYNOPSIS
  真实 MySQL 库上的 WP 默认派生尺寸集与 srcset 上限回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖（G-28 / Q24）：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 上传一张 1600×1000 大图；
    3. 库内 `_wp_attachment_metadata` 的 sizes 含 thumbnail / medium / medium_large /
       large / 1536x1536，且不含 2048x2048（原图小于 2048，不放大）；
    4. thumbnail 为 150×150 精确裁剪，其余档按宽等比缩、高不限；
    5. 每个派生档的物理文件都存在；
    6. 附件页 srcset 含 1536w 候选、且不出现超过 max_srcset_image_width（2048）的候选；
    7. 删除附件后记录、原图与全部派生文件都清空，user_pass 回退基线。

  口径：对齐 `wp_get_registered_image_subsizes()` 与 `wp_calculate_image_srcset()`
  （thumbnail 裁剪、medium_large 768、1536、2048、srcset 上限 2048）。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaSizesAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$UploadDir = (Join-Path $PSScriptRoot "../uploads"),
    [string]$TestLogin = "admin",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$createdAttachmentId = 0
$createdAttachmentFile = ""
$allFiles = New-Object System.Collections.Generic.List[string]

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

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-MetadataJson([int64]$postId) {
    $line = Invoke-MysqlSql "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$postId AND meta_key='_wp_attachment_metadata' LIMIT 1;"
    ($line | Select-Object -Last 1).Trim()
}

function Get-UploadAbsPath([string]$relative) {
    Join-Path $UploadDir ($relative -replace '/', [System.IO.Path]::DirectorySeparatorChar)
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
    Save-TestPng -Path $pngPath -Width 1600 -Height 1000 -Red 60 -Green 80 -Blue 120 | Out-Null

    # 5. 上传大图
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -Form @{
        title = "多尺寸回归大图"
        alt   = "多尺寸替代文本"
        file  = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    $allFiles.Add($createdAttachmentFile)
    Assert-True ($upload.item.width -eq 1600 -and $upload.item.height -eq 1000) "原图尺寸 1600×1000（实际 $($upload.item.width)×$($upload.item.height)）"

    # 6. 解析库内 metadata，核验 WP 默认尺寸集
    $metaRaw = Get-MetadataJson $createdAttachmentId
    Assert-True (-not [string]::IsNullOrEmpty($metaRaw)) "库内写入 _wp_attachment_metadata"
    $meta = $metaRaw | ConvertFrom-Json
    $sizes = $meta.sizes
    $labels = @($sizes.PSObject.Properties.Name)
    Assert-True ($labels -contains "thumbnail") "含 thumbnail 档"
    Assert-True ($labels -contains "medium") "含 medium 档"
    Assert-True ($labels -contains "medium_large") "含 medium_large 档（G-28 新增）"
    Assert-True ($labels -contains "large") "含 large 档"
    Assert-True ($labels -contains "1536x1536") "含 1536x1536 档（G-28 新增）"
    Assert-True (-not ($labels -contains "2048x2048")) "不含 2048x2048 档（1600 宽不放大）"
    Assert-True ($null -eq $meta.original_image) "未超 2560 阈值时不记 original_image"

    if ($labels -contains "thumbnail") {
        Assert-True ([int]$sizes.thumbnail.width -eq 150 -and [int]$sizes.thumbnail.height -eq 150) "thumbnail 裁剪为 150×150（实际 $($sizes.thumbnail.width)×$($sizes.thumbnail.height)）"
    }
    if ($labels -contains "medium") {
        Assert-True ([int]$sizes.medium.width -eq 300) "medium 宽 300（实际 $($sizes.medium.width)）"
    }
    if ($labels -contains "medium_large") {
        Assert-True ([int]$sizes.medium_large.width -eq 768) "medium_large 宽 768（实际 $($sizes.medium_large.width)）"
    }
    if ($labels -contains "large") {
        Assert-True ([int]$sizes.large.width -eq 1024) "large 宽 1024（实际 $($sizes.large.width)）"
    }
    if ($labels -contains "1536x1536") {
        Assert-True ([int]$sizes."1536x1536".width -eq 1536) "1536x1536 宽 1536（实际 $($sizes.'1536x1536'.width)）"
    }

    # 7. 每个派生档的物理文件都存在
    $fileDir = Split-Path $createdAttachmentFile -Parent
    foreach ($label in $labels) {
        $size = $sizes.$label
        $rel = Join-Path $fileDir $size.file
        $allFiles.Add(($rel -replace '\\', '/'))
        Assert-True (Test-Path (Get-UploadAbsPath $rel)) "派生文件存在：$($size.file)"
    }

    # 8. 附件页 srcset：含 1536w，且不超 2048 上限
    $page = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/attachment/$createdAttachmentId"
    $html = "$($page.Content)"
    Assert-True ($html -match 'srcset="') "附件页输出 srcset"
    Assert-True ($html -match "1536w") "srcset 含 1536w 候选"
    Assert-True (-not ($html -match "2560w")) "srcset 不含超过 max_srcset_image_width 的候选"

    # 9. 删除附件（走 API，验证记录 + 全部物理文件一起清理）
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$createdAttachmentId/delete" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    Assert-True ((Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;") -eq 0) "删除后附件记录已清除"
    $leftover = @($allFiles | Where-Object { Test-Path (Get-UploadAbsPath $_) })
    Assert-True ($leftover.Count -eq 0) "删除后原图与派生文件全部清理（残留 $($leftover.Count) 个）"
} finally {
    # 10. 兜底清理（API 删除失败时）
    if ($createdAttachmentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;" | Out-Null
    }
    foreach ($rel in $allFiles) {
        $abs = Get-UploadAbsPath $rel
        if (Test-Path $abs) { Remove-Item $abs -Force }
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
