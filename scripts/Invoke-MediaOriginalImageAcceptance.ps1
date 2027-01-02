<#
.SYNOPSIS
  真实 MySQL 库上的「上传保原图」回归脚本：超阈值另存 -scaled、original_image 记录、srcset 2048 上限、删除级联原图（可复跑、自清理）。

.DESCRIPTION
  覆盖（G-29 / Q25）：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 上传一张 2600×800 PNG（超过 `big_image_size_threshold` 缺省 2560）；
    3. `_wp_attached_file` 指向 `-scaled` 文件，metadata 宽高为缩放后尺寸；
    4. metadata.original_image 记录上传原件 basename；
    5. 原件在 uploads 目录中保留，且 IHDR 仍是 2600×800（字节未被重编码）；
    6. `-scaled` 文件 IHDR 为 2560 宽；派生档最大不超过 2048；
    7. 附件页 srcset 含 2048w、不含 2560w（`max_srcset_image_width` 截断）；
    8. 删除附件后记录、`-scaled`、全部派生档与保留的原件都清空；
    9. user_pass 回退基线。

  口径：对齐 `wp_create_image_subsizes()`（2560 阈值 + `_wp_image_meta_replace_original()`
  的 `original_image`）与 `wp_calculate_image_srcset()`（2048 上限）。
  EXIF 方向≠1 另存 `-rotated` 的口径由 `src/media.rs` 单测覆盖（跨平台，含方向标记断言）。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaOriginalImageAcceptance.ps1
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
$originalImageName = ""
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

# 读 PNG 的 IHDR 宽高（字节 16..23，大端），用于确认落盘文件真实尺寸。
function Get-PngSize([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes($path)
    if ($bytes.Length -lt 24) { return $null }
    $w = ([int64]$bytes[16] -shl 24) -bor ([int64]$bytes[17] -shl 16) -bor ([int64]$bytes[18] -shl 8) -bor [int64]$bytes[19]
    $h = ([int64]$bytes[20] -shl 24) -bor ([int64]$bytes[21] -shl 16) -bor ([int64]$bytes[22] -shl 8) -bor [int64]$bytes[23]
    return @{ Width = $w; Height = $h }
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

$pngPath = Join-Path $env:TEMP "wp-media-original.png"
$uploadName = "wp-media-original.png"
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

    # 4. 生成 2600×800 大图 PNG（超过 2560 阈值；纯托管写 PNG，无 GDI+ 依赖）
    Save-TestPng -Path $pngPath -Width 2600 -Height 800 -Red 90 -Green 40 -Blue 160 | Out-Null
    $uploadSize = Get-PngSize $pngPath
    Assert-True ($uploadSize.Width -eq 2600 -and $uploadSize.Height -eq 800) "测试图尺寸 2600×800"

    # 5. 上传
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -Form @{
        title = "保原图回归大图"
        alt   = "保原图替代文本"
        file  = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    $allFiles.Add($createdAttachmentFile)
    Assert-True ([int]$upload.item.width -eq 2560) "full 宽被缩到 big_image_size_threshold=2560（实际 $($upload.item.width)）"
    Assert-True ($createdAttachmentFile -match '-scaled\.png$') "_wp_attached_file 指向 -scaled 文件（实际 $createdAttachmentFile）"

    # 6. 库内 metadata
    $metaRaw = Get-MetadataJson $createdAttachmentId
    Assert-True (-not [string]::IsNullOrEmpty($metaRaw)) "库内写入 _wp_attachment_metadata"
    $meta = $metaRaw | ConvertFrom-Json
    $originalImageName = "$($meta.original_image)"
    Assert-True ($originalImageName -eq "wp-media-original.png") "original_image 记录原件 basename（实际 $originalImageName）"
    Assert-True ([int]$meta.width -eq 2560) "metadata 宽为缩放后 2560"
    $labels = @($meta.sizes.PSObject.Properties.Name)
    Assert-True ($labels -contains "2048x2048") "由 2600 宽原图生成 2048x2048 档"
    $tooWide = @($labels | Where-Object { [int]$meta.sizes.$_.width -gt 2048 })
    Assert-True ($tooWide.Count -eq 0) "全部派生档宽度不超过 2048（越界项 $($tooWide.Count) 个）"

    # 7. 磁盘上原件保留且尺寸未变，-scaled 真实尺寸 2560 宽
    $fileDir = Split-Path $createdAttachmentFile -Parent
    $originalRel = Join-Path $fileDir $originalImageName
    $allFiles.Add(($originalRel -replace '\\', '/'))
    $originalAbs = Get-UploadAbsPath $originalRel
    Assert-True (Test-Path $originalAbs) "原件保留在 uploads 目录：$originalImageName"
    if (Test-Path $originalAbs) {
        $keptSize = Get-PngSize $originalAbs
        Assert-True ($keptSize.Width -eq 2600 -and $keptSize.Height -eq 800) "原件仍是 2600×800（实际 $($keptSize.Width)×$($keptSize.Height)）"
    }
    $scaledAbs = Get-UploadAbsPath $createdAttachmentFile
    if (Test-Path $scaledAbs) {
        $scaledSize = Get-PngSize $scaledAbs
        Assert-True ([int]$scaledSize.Width -eq 2560) "-scaled 文件真实宽度 2560（实际 $($scaledSize.Width)）"
    } else {
        Assert-True $false "-scaled 文件应存在于磁盘"
    }
    foreach ($label in $labels) {
        $size = $meta.sizes.$label
        $rel = Join-Path $fileDir $size.file
        $allFiles.Add(($rel -replace '\\', '/'))
        Assert-True (Test-Path (Get-UploadAbsPath $rel)) "派生文件存在：$($size.file)"
    }

    # 8. 附件页 srcset 按 max_srcset_image_width=2048 截断
    $page = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/attachment/$createdAttachmentId"
    $html = "$($page.Content)"
    Assert-True ($html -match 'srcset="') "附件页输出 srcset"
    Assert-True ($html -match "2048w") "srcset 含 2048w 候选"
    Assert-True (-not ($html -match "2560w")) "srcset 不含 2560w（full 超过上限被剔除）"

    # 9. 删除附件：记录 + -scaled + 派生档 + 保留原件一起清空
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$createdAttachmentId/delete" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    Assert-True ((Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;") -eq 0) "删除后附件记录已清除"
    $leftover = @($allFiles | Where-Object { Test-Path (Get-UploadAbsPath $_) })
    Assert-True ($leftover.Count -eq 0) "删除后 -scaled、派生档与保留原件全部清理（残留 $($leftover.Count) 个）"
    Assert-True (-not (Test-Path $originalAbs)) "保留的原件随附件删除一起清理"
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
