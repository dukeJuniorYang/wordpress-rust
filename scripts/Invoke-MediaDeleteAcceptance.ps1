<#
.SYNOPSIS
  真实 MySQL 库上的媒体附件删除与列表关键词筛选回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：删除接口返回 401；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 关键词筛选：按标题、文件名片段命中基线附件；不匹配关键词返回空；
    4. 上传一张临时附件，列表与筛选均可查到；
    5. 删除附件：POST /admin/api/media/{id}/delete 返回 200，列表不再含该附件，
       DB 侧 posts 行与 postmeta 均已清除；预置的「文章封面指向该附件」引用被一并清掉，
       且文章本身不被级联删除；
    6. 重复删除已不存在附件、删除不存在 ID 均返回 404；
    7. 清理：临时附件物理文件与缩略图，user_pass 写回占位符，基线附件不动。

  口径：删除清数据库记录、postmeta、术语关系与关联评论；按 WP `wp_delete_attachment()`
  口径同时清掉别处指向该附件的 `_thumbnail_id`（不级联删文章、不动正文内嵌链接）；物理
  文件由服务端按 F10 级联清理（共用文件保留，详见 Invoke-AttachmentCascadeAcceptance.ps1），
  本脚本 finally 仅做兜底清理。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaDeleteAcceptance.ps1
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
$createdThumbnailFile = ""
$coverPostId = 0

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

function Get-ResponseHeader($response, [string]$name) {
    $values = $response.Headers.GetValues($name)
    if ($values) { return ($values | Select-Object -First 1) }
    return $null
}

function Get-MediaList([string]$query) {
    $url = "$BaseUrl/admin/api/media"
    if ($query) { $url = "$url`?q=" + [uri]::EscapeDataString($query) }
    Invoke-RestMethod -UseBasicParsing $url -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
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

    # 5. 基线列表与基线附件
    $baseline = Get-MediaList $null
    Assert-True ($baseline.count -ge 1) "基线媒体列表非空（count=$($baseline.count)）"
    $baselineItem = $baseline.items | Select-Object -First 1
    Assert-True ($null -ne $baselineItem) "基线存在可参照的附件"

    # 6. 关键词筛选：标题命中 / 文件名命中 / 不命中
    if ($baselineItem) {
        $titleFragment = ($baselineItem.title -split '\s+')[0]
        if ($titleFragment) {
            $byTitle = Get-MediaList $titleFragment
            $hit = $byTitle.items | Where-Object { $_.id -eq $baselineItem.id }
            Assert-True ($null -ne $hit) "按标题片段“$titleFragment”命中基线附件"
        }
        $fileFragment = [System.IO.Path]::GetFileName($baselineItem.file_path)
        if ($fileFragment) {
            $byFile = Get-MediaList $fileFragment
            $hitFile = $byFile.items | Where-Object { $_.id -eq $baselineItem.id }
            Assert-True ($null -ne $hitFile) "按文件名“$fileFragment”命中基线附件"
        }
    }
    $miss = Get-MediaList "zzz-no-such-attachment-xyz"
    Assert-True ($miss.count -eq 0) "不匹配关键词返回空列表（count=$($miss.count)）"

    # 7. 生成并上传一张临时附件
    $pngPath = Join-Path $env:TEMP "wp-media-delete-acceptance.png"
    Save-TestPng -Path $pngPath -Width 200 -Height 120 -Red 160 -Green 60 -Blue 40 | Out-Null

    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -Form @{
        title = "删除回归临时附件"
        alt   = "删除回归替代文本"
        file  = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    $createdThumbnailFile = $upload.item.thumbnail_file

    $filterUpload = Get-MediaList "删除回归临时附件"
    $uploadHit = $filterUpload.items | Where-Object { $_.id -eq $createdAttachmentId }
    Assert-True ($null -ne $uploadHit) "删除前按标题可筛到临时附件"

    # 7.1 预置一条「文章封面指向该附件」的引用，验证删除附件时会一并清理（WP wp_delete_attachment 口径）
    $coverPostId = Get-Scalar "SELECT p.ID FROM ${TablePrefix}posts p WHERE p.post_type='post' AND p.post_status IN ('publish','draft') AND NOT EXISTS (SELECT 1 FROM ${TablePrefix}postmeta pm WHERE pm.post_id=p.ID AND pm.meta_key='_thumbnail_id') ORDER BY p.ID LIMIT 1;"
    if ($coverPostId -gt 0) {
        Invoke-MysqlSql "INSERT INTO ${TablePrefix}postmeta (post_id, meta_key, meta_value) VALUES ($coverPostId, '_thumbnail_id', '$createdAttachmentId');" | Out-Null
        $refBefore = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id' AND meta_value='$createdAttachmentId';"
        Assert-True ($refBefore -eq 1) "预置文章封面引用成功（post=$coverPostId，附件=$createdAttachmentId）"
    } else {
        Write-Host "[SKIP] 库中没有无封面的文章，跳过封面引用清理断言" -ForegroundColor Yellow
    }

    # 8. 删除附件并核验列表与数据库
    $deleted = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$createdAttachmentId/delete" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($deleted.status -eq "deleted") "删除接口返回 status=deleted"

    $afterList = Get-MediaList $null
    $still = $afterList.items | Where-Object { $_.id -eq $createdAttachmentId }
    Assert-True ($null -eq $still) "删除后列表不再含该附件"

    $metaCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;"
    $postCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;"
    Assert-True ($metaCount -eq 0) "删除后 postmeta 已清空（$metaCount 行）"
    Assert-True ($postCount -eq 0) "删除后 posts 行已清除（$postCount 行）"

    if ($coverPostId -gt 0) {
        $refAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id' AND meta_value='$createdAttachmentId';"
        Assert-True ($refAfter -eq 0) "删除附件后别处 _thumbnail_id 引用已清除（残留 $refAfter 行）"
        $coverPostAlive = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$coverPostId;"
        Assert-True ($coverPostAlive -eq 1) "清封面引用未级联删除文章（post=$coverPostId 仍在）"
    }

    # 9. 重复删除 / 不存在 ID 返回 404
    $again = $false
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/$createdAttachmentId/delete" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
        $again = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "重复删除已不存在附件返回 404（实际 $code）"
    }
    Assert-True (-not $again) "重复删除不应成功"

    $missing = $false
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/999999/delete" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
        $missing = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "删除不存在附件 ID 返回 404（实际 $code）"
    }
    Assert-True (-not $missing) "删除不存在附件不应成功"
} finally {
    # 10. 清理临时附件物理文件与缩略图，回退 user_pass。
    if ($createdAttachmentFile) {
        $rel = $createdAttachmentFile -replace '/', [System.IO.Path]::DirectorySeparatorChar
        $abs = Join-Path $UploadDir $rel
        if (Test-Path $abs) { Remove-Item $abs -Force }
        if ($createdThumbnailFile) {
            $thumbAbs = Join-Path $UploadDir ($createdThumbnailFile -replace '/', [System.IO.Path]::DirectorySeparatorChar)
            if (Test-Path $thumbAbs) { Remove-Item $thumbAbs -Force }
        }
    }
    if ($coverPostId -gt 0 -and $createdAttachmentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id' AND meta_value='$createdAttachmentId';" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    if (Test-Path $pngPath) { Remove-Item $pngPath -Force -ErrorAction SilentlyContinue }
}

# 11. 基线回退核验：临时附件记录不应残留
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
