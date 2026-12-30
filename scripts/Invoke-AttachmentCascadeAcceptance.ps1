<#
.SYNOPSIS
  真实 MySQL 库上的附件删除级联回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 F10（附件删除级联，对应 D-05 / Q11）：
    1. 未登录拦截：删除接口返回 401；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 上传两张临时图片 A、B；
    4. 直接在 DB 为 A 挂一条评论、一条分类术语关系；
    5. 把 B 的元数据 thumbnail 指向 A 的缩略图文件名，构造共用引用；
    6. 删除 A：
       - posts / postmeta / 评论 / 术语关系行均清空；
       - A 的原图物理文件已移除；
       - A 的缩略图因被 B 引用而保留（共用文件保护）；
    7. 删除 B：B 原图物理文件移除；
    8. 清理临时物理文件，回退 user_pass 与基线附件。

  口径：删文章不级联删附件；正文 / 封面引用不检测。共用判定按相对路径被其他附件
  元数据（原图 file_path 或 sizes[*].file）引用计数。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AttachmentCascadeAcceptance.ps1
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
$attachmentAId = 0
$attachmentAFile = ""
$attachmentAThumb = ""
$attachmentBId = 0
$attachmentBFile = ""
$tempPngA = Join-Path $env:TEMP "wp-attachment-cascade-a.png"
$tempPngB = Join-Path $env:TEMP "wp-attachment-cascade-b.png"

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

function Get-AbsolutePath([string]$relative) {
    $normalized = $relative -replace '/', '\'
    return Join-Path $UploadDir $normalized
}

function Test-FileExists([string]$relative) {
    if ([string]::IsNullOrEmpty($relative)) { return $false }
    return Test-Path (Get-AbsolutePath $relative)
}

function New-TempPng([string]$path, [int]$red, [int]$green, [int]$blue) {
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 200, 120
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb($red, $green, $blue))
    $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()
}

function Upload-TempAttachment([string]$title, [string]$pngPath) {
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = $title
        alt   = "级联回归替代文本"
        file  = Get-Item $pngPath
    }
    return $upload
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录删除拦截
try {
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/1/delete" | Out-Null
    Assert-True $false "未登录删除附件应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录删除接口返回 401（实际 $code）"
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

    # 5. 上传两张临时图片 A、B
    New-TempPng $tempPngA 160 60 40
    New-TempPng $tempPngB 40 80 160

    $uploadA = Upload-TempAttachment "级联回归临时附件 A" $tempPngA
    Assert-True ($uploadA.id -gt 0) "上传 A 成功返回新附件 ID（id=$($uploadA.id)）"
    $attachmentAId = [int64]$uploadA.id
    $attachmentAFile = $uploadA.item.file_path
    $attachmentAThumb = $uploadA.item.thumbnail_file

    $uploadB = Upload-TempAttachment "级联回归临时附件 B" $tempPngB
    Assert-True ($uploadB.id -gt 0) "上传 B 成功返回新附件 ID（id=$($uploadB.id)）"
    $attachmentBId = [int64]$uploadB.id
    $attachmentBFile = $uploadB.item.file_path

    Assert-True (Test-FileExists $attachmentAFile) "删除前 A 原图物理文件存在"
    Assert-True (Test-FileExists $attachmentAThumb) "删除前 A 缩略图物理文件存在"
    Assert-True (Test-FileExists $attachmentBFile) "删除前 B 原图物理文件存在"

    # 6. 为 A 挂一条评论与一条分类术语关系（直接落库，模拟既有级联对象）
    Invoke-MysqlSql (
        "INSERT INTO ${TablePrefix}comments " +
        "(comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, " +
        "comment_date, comment_date_gmt, comment_content, comment_approved, comment_type, comment_parent, user_id) " +
        "VALUES ($attachmentAId, '级联评论', '', '', '', NOW(), NOW(), '待随附件删除的评论', '1', 'comment', 0, 0);"
    ) | Out-Null

    $categoryTt = Invoke-MysqlSql "SELECT term_taxonomy_id FROM ${TablePrefix}term_taxonomy WHERE taxonomy='category' LIMIT 1;" | Select-Object -Last 1
    if ($categoryTt -match '^\s*(\d+)\s*$') {
        $ttId = [int64]$Matches[1]
        Invoke-MysqlSql "INSERT INTO ${TablePrefix}term_relationships (object_id, term_taxonomy_id, term_order) VALUES ($attachmentAId, $ttId, 0);" | Out-Null
    }

    $commentBefore = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_post_ID=$attachmentAId;"
    $relationBefore = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE object_id=$attachmentAId;"
    Assert-True ($commentBefore -eq 1) "删除前 A 挂有 1 条评论（实际 $commentBefore）"
    Assert-True ($relationBefore -eq 1) "删除前 A 挂有 1 条术语关系（实际 $relationBefore）"

    # 7. 让 B 的元数据 thumbnail 指向 A 的缩略图文件名，构造共用引用
    $aThumbBase = Split-Path $attachmentAThumb -Leaf
    $sharedMeta = '{"width":200,"height":120,"filesize":0,"sizes":{"thumbnail":{"file":"' + $aThumbBase + '","width":150,"height":150,"mime-type":"image/png"}}}'
    $escapedMeta = $sharedMeta.Replace("'", "''")
    Invoke-MysqlSql "UPDATE ${TablePrefix}postmeta SET meta_value='$escapedMeta' WHERE post_id=$attachmentBId AND meta_key='_wp_attachment_metadata';" | Out-Null

    # 8. 删除 A
    $deletedA = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$attachmentAId/delete" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($deletedA.status -eq "deleted") "删除 A 返回 status=deleted"

    # 9. 数据库侧级联核验
    $metaA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$attachmentAId;"
    $postA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$attachmentAId;"
    $commentA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_post_ID=$attachmentAId;"
    $relationA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE object_id=$attachmentAId;"
    Assert-True ($metaA -eq 0) "删除 A 后 postmeta 已清空（$metaA 行）"
    Assert-True ($postA -eq 0) "删除 A 后 posts 行已清除（$postA 行）"
    Assert-True ($commentA -eq 0) "删除 A 后关联评论已清空（$commentA 行）"
    Assert-True ($relationA -eq 0) "删除 A 后术语关系已清空（$relationA 行）"

    # 10. 物理文件核验：原图移除，共用缩略图保留
    Assert-True (-not (Test-FileExists $attachmentAFile)) "删除 A 后 A 原图物理文件已移除"
    Assert-True (Test-FileExists $attachmentAThumb) "删除 A 后被 B 引用的共用缩略图保留"

    # 11. 删除 B
    $deletedB = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$attachmentBId/delete" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($deletedB.status -eq "deleted") "删除 B 返回 status=deleted"
    Assert-True (-not (Test-FileExists $attachmentBFile)) "删除 B 后 B 原图物理文件已移除"

    # 12. 重复删除 / 不存在 ID 返回 404
    $again = $false
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$attachmentAId/delete" -Headers @{ Cookie = $sessionCookie } | Out-Null
        $again = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "重复删除已不存在附件返回 404（实际 $code）"
    }
    Assert-True (-not $again) "重复删除不应成功"
} finally {
    # 13. 清理临时物理文件，回退 user_pass。
    foreach ($rel in @($attachmentAFile, $attachmentAThumb, $attachmentBFile)) {
        if ($rel -and (Test-FileExists $rel)) {
            Remove-Item (Get-AbsolutePath $rel) -Force -ErrorAction SilentlyContinue
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    Remove-Item $tempPngA -Force -ErrorAction SilentlyContinue
    Remove-Item $tempPngB -Force -ErrorAction SilentlyContinue
}

# 14. 基线回退核验：临时附件记录不应残留
$residualA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$attachmentAId;"
$residualB = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$attachmentBId;"
Assert-True ($residualA -eq 0) "临时附件 A 记录无残留"
Assert-True ($residualB -eq 0) "临时附件 B 记录无残留"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
