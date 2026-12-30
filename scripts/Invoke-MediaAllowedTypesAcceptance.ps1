<#
.SYNOPSIS
  真实 MySQL 库上的「允许上传类型清单」配置化回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 读取站点设置基线，记录原 allowed_upload_mimes；
    3. 收窄清单为仅图片（png/jpg/jpeg/gif/webp）后，上传 txt 文档返回 400；
    4. 收窄清单内上传 PNG 图片仍成功；
    5. 恢复基线清单后，上传 txt 文档成功；
    6. 清理临时附件记录、postmeta、物理文件，回退站点设置与 user_pass。

  口径：类型清单存 wp_options `upload_mimes`（小写逗号分隔）；空值回退内置默认全集；
  图片仍按魔数解码识别，文档按扩展名映射 MIME。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaAllowedTypesAcceptance.ps1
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
$settingsBaseline = $null
$createdAttachmentIds = New-Object System.Collections.Generic.List[int64]
$createdAttachmentFiles = New-Object System.Collections.Generic.List[string]
$createdDerivedFiles = New-Object System.Collections.Generic.List[string]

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

function New-SettingsPatch($baseline, [string]$allowedMimes) {
    [ordered]@{
        title                 = $baseline.title
        tagline               = $baseline.tagline
        home                  = $baseline.home
        site_url              = $baseline.site_url
        posts_per_page        = $baseline.posts_per_page
        permalink_structure   = $baseline.permalink_structure
        category_base         = $baseline.category_base
        tag_base              = $baseline.tag_base
        timezone_string       = $baseline.timezone_string
        gmt_offset            = $baseline.gmt_offset
        date_format           = $baseline.date_format
        time_format           = $baseline.time_format
        comments_per_page     = $baseline.comments_per_page
        comment_order         = $baseline.comment_order
        thread_comments       = $baseline.thread_comments
        thread_comments_depth = $baseline.thread_comments_depth
        show_on_front         = $baseline.show_on_front
        page_on_front         = $baseline.page_on_front
        page_for_posts        = $baseline.page_for_posts
        admin_email           = $baseline.admin_email
        default_category      = $baseline.default_category
        page_for_privacy_policy = $baseline.page_for_privacy_policy
        blog_public           = $baseline.blog_public
        default_comment_status = $baseline.default_comment_status
        thumbnail_size_w      = $baseline.thumbnail_size_w
        thumbnail_size_h      = $baseline.thumbnail_size_h
        allowed_upload_mimes  = $allowedMimes
    }
}

function Save-Settings($patch) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/settings" `
        -ContentType "application/json" `
        -Body ($patch | ConvertTo-Json -Depth 8) `
        -Headers @{ Cookie = $sessionCookie } | Out-Null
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

$txtPath = Join-Path $env:TEMP "wp-media-allowed-types.txt"
$pngPath = Join-Path $env:TEMP "wp-media-allowed-types.png"
[System.IO.File]::WriteAllText($txtPath, "配置化类型清单回归占位文本", [System.Text.Encoding]::UTF8)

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

    # 4. 读取设置基线
    $settingsBaseline = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($null -ne $settingsBaseline.title) "读取站点设置基线成功"
    Write-Host "基线允许类型：$($settingsBaseline.allowed_upload_mimes)"

    # 5. 收窄清单为仅图片
    Save-Settings (New-SettingsPatch $settingsBaseline "png,jpg,jpeg,gif,webp")
    $afterNarrow = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($afterNarrow.allowed_upload_mimes -eq "png,jpg,jpeg,gif,webp") "清单收窄为仅图片（实际 $($afterNarrow.allowed_upload_mimes)）"

    # 6. 收窄后上传 txt 文档应 400
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
            title = "收窄后文档"
            file  = Get-Item $txtPath
        } | Out-Null
        Assert-True $false "清单不含文档类型时 txt 应被拒绝"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "清单收窄后上传 txt 返回 400（实际 $code）"
    }

    # 7. 收窄清单内上传 PNG 图片仍成功
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 200, 120
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb(70, 90, 130))
    $bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()

    $imageUpload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "收窄后图片"
        file  = Get-Item $pngPath
    }
    Assert-True ($imageUpload.id -gt 0) "清单收窄后图片仍可上传（id=$($imageUpload.id)）"
    $createdAttachmentIds.Add([int64]$imageUpload.id)
    $createdAttachmentFiles.Add($imageUpload.item.file_path)
    if ($imageUpload.item.thumbnail_file) {
        $createdDerivedFiles.Add($imageUpload.item.thumbnail_file)
    }

    # 8. 恢复基线清单后上传 txt 成功
    Save-Settings (New-SettingsPatch $settingsBaseline $settingsBaseline.allowed_upload_mimes)
    $docUpload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "恢复后文档"
        file  = Get-Item $txtPath
    }
    Assert-True ($docUpload.id -gt 0) "恢复基线清单后 txt 可上传（id=$($docUpload.id)）"
    Assert-True ($docUpload.item.mime_type -eq "text/plain") "恢复后文档 MIME=text/plain（实际 $($docUpload.item.mime_type)）"
    $createdAttachmentIds.Add([int64]$docUpload.id)
    $createdAttachmentFiles.Add($docUpload.item.file_path)
} finally {
    # 9. 清理临时附件、回退站点设置与 user_pass。
    foreach ($id in $createdAttachmentIds) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
    }
    foreach ($file in $createdAttachmentFiles) {
        $abs = Join-Path $UploadDir ($file -replace '/', '\')
        if (Test-Path $abs) { Remove-Item $abs -Force }
    }
    foreach ($derived in $createdDerivedFiles) {
        $abs = Join-Path $UploadDir ($derived -replace '/', '\')
        if (Test-Path $abs) { Remove-Item $abs -Force }
    }
    if ($null -ne $settingsBaseline) {
        Save-Settings (New-SettingsPatch $settingsBaseline $settingsBaseline.allowed_upload_mimes)
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    Remove-Item $txtPath -Force -ErrorAction SilentlyContinue
    Remove-Item $pngPath -Force -ErrorAction SilentlyContinue
}

# 10. 基线回退核验
foreach ($id in $createdAttachmentIds) {
    $residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$id;"
    Assert-True ($residual -eq 0) "临时附件 $id 无残留"
}
$settingsRestored = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
Assert-True ($settingsRestored.allowed_upload_mimes -eq $settingsBaseline.allowed_upload_mimes) "允许类型清单回退基线（$($settingsRestored.allowed_upload_mimes)）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
