<#
.SYNOPSIS
  真实 MySQL 库上的对外可索引能力（G-16）与附件详情页 / srcset / 图片旋转（G-18）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. canonical 注入：首页自指、文章页自指、查询串不进 canonical、后台页不注入；
    2. sitemap.xml：200 + urlset + 首页 / 文章 URL + lastmod 带站点偏移；
    3. 日期归档：非零填充路径 301 到零填充规范路径，规范路径 200；
    4. 附件详情页：图片页 200，含原图 + srcset + sizes + 尺寸行 + 归属文章链接；
       不存在的附件 404；非图片附件只给文件直链、不输出 img；
    5. 文章封面 srcset：文章挂封面后详情页 figure 内 img 带 srcset / sizes；
    6. 图片旋转：编辑页有旋转入口与派生档清单；POST 90° 后宽高互换、派生档重建；
       非法角度返回 400；
    7. 清理：临时附件记录 + postmeta + 物理文件（原图与全部派生档）、文章封面回退、user_pass 回退。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-PublicMediaAcceptance.ps1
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
$imageAttachmentId = 0
$documentAttachmentId = 0
$imageBase = ""
$attachmentDir = ""
$coverPostId = 0
$coverBackupRows = @()
$originalHash = ""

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

function Get-Text([string]$sql) {
    (Invoke-MysqlSql $sql | Select-Object -Last 1)
}

# 取一个页面：不跟随重定向，301 与 4xx 都以异常形式出现，统一拿状态码 / 响应头 / 正文。
function Get-Raw([string]$path, [hashtable]$extraHeaders = @{}) {
    $headers = @{}
    foreach ($entry in $extraHeaders.GetEnumerator()) { $headers[$entry.Key] = $entry.Value }
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Get "$BaseUrl$path" `
            -Headers $headers -MaximumRedirection 0
        return @{
            Status   = [int]$response.StatusCode
            Body     = [string]$response.Content
            Location = (Get-ResponseHeader $response "Location")
        }
    } catch {
        $status = 0
        $content = ""
        $location = $null
        if ($_.Exception.Response) {
            $status = [int]$_.Exception.Response.StatusCode.value__
            $location = Get-ResponseHeader $_.Exception.Response "Location"
        }
        if ($_.Exception.ErrorDetails -and $_.Exception.ErrorDetails.Message) {
            $content = [string]$_.Exception.ErrorDetails.Message
        }
        return @{ Status = $status; Body = $content; Location = $location }
    }
}

function Get-AdminPage([string]$path) {
    return Get-Raw $path (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function Submit-Form([string]$path, [hashtable]$fields) {
    $pairs = foreach ($entry in $fields.GetEnumerator()) {
        "$($entry.Key)=" + [uri]::EscapeDataString([string]$entry.Value)
    }
    $body = $pairs -join "&"
    $headers = Get-AdminHeaders $BaseUrl $sessionCookie
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -Headers $headers -MaximumRedirection 0
        return @{ Status = [int]$response.StatusCode; Body = [string]$response.Content }
    } catch {
        $status = 0
        $content = ""
        if ($_.Exception.Response) { $status = [int]$_.Exception.Response.StatusCode.value__ }
        if ($_.Exception.ErrorDetails -and $_.Exception.ErrorDetails.Message) {
            $content = [string]$_.Exception.ErrorDetails.Message
        }
        return @{ Status = $status; Body = $content }
    }
}

function Get-AttachmentSizeFiles([int64]$attachmentId) {
    $raw = Get-Text "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$attachmentId AND meta_key='_wp_attachment_metadata';"
    if ([string]::IsNullOrWhiteSpace($raw)) { return @() }
    try {
        $meta = $raw | ConvertFrom-Json
    } catch {
        return @()
    }
    $files = New-Object System.Collections.Generic.List[string]
    foreach ($name in $meta.sizes.PSObject.Properties.Name) {
        $files.Add([string]$meta.sizes.$name.file)
    }
    return $files.ToArray()
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线：站点 home、一篇已发布文章
$siteHome = (Get-Text "SELECT option_value FROM ${TablePrefix}options WHERE option_name='home';").Trim().TrimEnd('/')
Assert-True (-not [string]::IsNullOrWhiteSpace($siteHome)) "读到站点 home 选项（$siteHome）"

$postRow = Get-Text "SELECT CONCAT(ID, CHAR(9), post_name, CHAR(9), DATE_FORMAT(post_date,'%Y-%m-%d')) FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='publish' ORDER BY ID LIMIT 1;"
$postParts = @()
if ($postRow) { $postParts = $postRow -split "`t" }
Assert-True ($postParts.Count -eq 3) "基线存在已发布文章（$postRow）"
$coverPostId = if ($postParts.Count -eq 3) { [int64]$postParts[0] } else { 0 }
$postSlug = if ($postParts.Count -eq 3) { $postParts[1] } else { "" }
$postDate = if ($postParts.Count -eq 3) { $postParts[2] } else { "" }

# 3. 预置可登录哈希（记原值以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$pngPath = Join-Path $env:TEMP "wp-public-media.png"
$txtPath = Join-Path $env:TEMP "wp-public-media.txt"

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

    # 5. canonical（G-16）
    $siteHomePage = Get-Raw "/"
    Assert-True ($siteHomePage.Status -eq 200) "首页返回 200（实际 $($siteHomePage.Status)）"
    Assert-True ($siteHomePage.Body -match [regex]::Escape("<link rel=""canonical"" href=""$siteHome/"">")) "首页注入自指 canonical（$siteHome/）"

    if ($postSlug) {
        $postPage = Get-Raw "/$postSlug/"
        Assert-True ($postPage.Status -eq 200) "文章页返回 200（实际 $($postPage.Status)）"
        Assert-True ($postPage.Body -match [regex]::Escape("<link rel=""canonical"" href=""$siteHome/$postSlug/"">")) "文章页注入带尾斜杠的自指 canonical（对齐 WP）"
    }

    $queryPage = Get-Raw "/?probe=canonical"
    Assert-True ($queryPage.Status -eq 200) "带查询串的首页返回 200（实际 $($queryPage.Status)）"
    Assert-True ($queryPage.Body -match [regex]::Escape("<link rel=""canonical"" href=""$siteHome/"">")) "查询串不进入 canonical"
    Assert-True (-not ($queryPage.Body -match 'canonical" href="[^"]*probe=canonical')) "canonical 不含查询串参数"

    $adminPage = Get-AdminPage "/admin/media"
    Assert-True ($adminPage.Status -eq 200) "后台媒体页返回 200（实际 $($adminPage.Status)）"
    Assert-True (-not ($adminPage.Body -match 'rel="canonical"')) "后台页不注入 canonical"

    # 6. sitemap.xml（G-16）
    $sitemap = Get-Raw "/sitemap.xml"
    Assert-True ($sitemap.Status -eq 200) "sitemap.xml 返回 200（实际 $($sitemap.Status)）"
    Assert-True ($sitemap.Body -match '<urlset') "sitemap 输出 urlset 根元素"
    Assert-True ($sitemap.Body -match [regex]::Escape("<loc>$siteHome/</loc>")) "sitemap 含首页 URL"
    if ($postSlug) {
        Assert-True ($sitemap.Body -match [regex]::Escape("<loc>$siteHome/$postSlug/</loc>")) "sitemap 含带尾斜杠的文章 URL"
    }
    Assert-True ($sitemap.Body -match '<lastmod>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}[+-]\d{2}:\d{2}</lastmod>') "sitemap 的 lastmod 为带站点偏移的 W3C 时间"

    # 7. 日期归档 301 规范化（G-16）
    if ($postDate -match '^(\d{4})-(\d{2})-(\d{2})$') {
        $year = [int]$Matches[1]
        $month = [int]$Matches[2]
        $day = [int]$Matches[3]
        $canonicalPath = "/{0:D4}/{1:D2}/{2:D2}" -f $year, $month, $day
        $loosePath = "/$year/$month/$day"
        if ($loosePath -ne $canonicalPath) {
            $loose = Get-Raw $loosePath
            Assert-True ($loose.Status -eq 301) "非零填充归档 $loosePath 返回 301（实际 $($loose.Status)）"
            Assert-True ($null -ne $loose.Location -and $loose.Location.Contains($canonicalPath)) "301 Location 指向规范路径 $canonicalPath（实际 $($loose.Location)）"
        } else {
            Assert-True $true "当前归档路径已是零填充形态，跳过 301 断言（$canonicalPath）"
        }
        $canonicalArchive = Get-Raw $canonicalPath
        Assert-True ($canonicalArchive.Status -eq 200) "零填充归档 $canonicalPath 返回 200（实际 $($canonicalArchive.Status)）"
    }

    # 8. 上传一张超过 large 边界的图片（1200×800 → 三档派生）
    Save-TestPng -Path $pngPath -Width 1200 -Height 800 -Red 70 -Green 90 -Blue 130 | Out-Null
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -Form @{
        title     = "公开媒体验收封面"
        alt       = "公开媒体验收替代文本"
        parent_id = "$coverPostId"
        file      = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "图片上传成功（id=$($upload.id)）"
    $imageAttachmentId = [int64]$upload.id
    $imageRelative = [string]$upload.item.file_path
    $imageBase = [System.IO.Path]::GetFileNameWithoutExtension($imageRelative)
    $attachmentDir = Split-Path -Parent ($imageRelative -replace '/', [System.IO.Path]::DirectorySeparatorChar)
    if ([string]::IsNullOrEmpty($attachmentDir)) { $attachmentDir = "." }

    $sizeFiles = Get-AttachmentSizeFiles $imageAttachmentId
    Assert-True ($sizeFiles.Count -eq 4) "1200×800 图片生成 4 档派生（thumbnail/medium/medium_large/large，实际 $($sizeFiles.Count) 档）"

    # 9. 编辑页：派生档清单与旋转入口
    $editPage = Get-AdminPage "/admin/media/$imageAttachmentId/edit"
    Assert-True ($editPage.Status -eq 200) "附件编辑页返回 200（实际 $($editPage.Status)）"
    Assert-True ($editPage.Body -match '尺寸：1200 × 800 像素') "编辑页展示原图尺寸"
    Assert-True ($editPage.Body -match 'large：1024 × 683 像素') "编辑页列出 large 派生档"
    Assert-True ($editPage.Body -match '顺时针 90°') "编辑页有顺时针 90° 旋转入口"
    Assert-True ($editPage.Body -match "/admin/media/$imageAttachmentId/rotate") "编辑页旋转表单指向 rotate 端点"
    Assert-True ($editPage.Body -match "/attachment/$imageAttachmentId") "编辑页有前台附件页链接"

    # 10. 附件详情页：原图 + srcset + 尺寸 + 归属
    $attachmentPage = Get-Raw "/attachment/$imageAttachmentId"
    Assert-True ($attachmentPage.Status -eq 200) "附件详情页返回 200（实际 $($attachmentPage.Status)）"
    Assert-True ($attachmentPage.Body -match [regex]::Escape("<img src=""/wp-content/uploads/$imageRelative""")) "附件页输出原图 img"
    Assert-True ($attachmentPage.Body -match 'srcset="') "附件页输出 srcset"
    Assert-True ($attachmentPage.Body -match [regex]::Escape("$imageBase-1024x683.png 1024w")) "srcset 含 large 派生档候选"
    Assert-True ($attachmentPage.Body -match [regex]::Escape("$imageBase.png 1200w")) "srcset 含原图候选"
    Assert-True ($attachmentPage.Body -match 'sizes="\(max-width: 1200px\) 100vw, 1200px"') "附件页输出 sizes 提示"
    Assert-True ($attachmentPage.Body -match '尺寸：1200 × 800 像素') "附件页展示尺寸"
    if ($postSlug) {
        Assert-True ($attachmentPage.Body -match "归属文章：") "附件页展示归属文章"
        Assert-True ($attachmentPage.Body -match [regex]::Escape("$siteHome/$postSlug")) "归属文章链接指向文章固定链接"
    }

    $missing = Get-Raw "/attachment/999999"
    Assert-True ($missing.Status -eq 404) "不存在的附件返回 404（实际 $($missing.Status)）"

    # 11. 非图片附件：文件直链、不输出 img
    Set-Content -LiteralPath $txtPath -Value "公开媒体验收文档正文" -Encoding utf8
    $docUpload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -Form @{
        title     = "公开媒体验收文档"
        alt       = ""
        parent_id = "0"
        file      = Get-Item $txtPath
    }
    Assert-True ($docUpload.id -gt 0) "文档上传成功（id=$($docUpload.id)）"
    $documentAttachmentId = [int64]$docUpload.id
    $docPage = Get-Raw "/attachment/$documentAttachmentId"
    Assert-True ($docPage.Status -eq 200) "文档附件页返回 200（实际 $($docPage.Status)）"
    Assert-True ($docPage.Body -match '下载 / 查看附件文件') "文档附件页给出文件直链"
    Assert-True (-not ($docPage.Body -match '<img')) "文档附件页不输出 img"

    # 12. 文章封面 srcset：挂封面后详情页 figure 内 img 带 srcset
    if ($coverPostId -gt 0) {
        $coverBackupRows = Invoke-MysqlSql "SELECT CONCAT(meta_id, CHAR(9), meta_value) FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id';"
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id';" | Out-Null
        Invoke-MysqlSql "INSERT INTO ${TablePrefix}postmeta (post_id, meta_key, meta_value) VALUES ($coverPostId, '_thumbnail_id', '$imageAttachmentId');" | Out-Null
        $postWithCover = Get-Raw "/$postSlug/"
        Assert-True ($postWithCover.Body -match 'class="thumbnail"') "文章详情页输出封面 figure"
        Assert-True ($postWithCover.Body -match 'srcset="') "封面 img 带 srcset"
        Assert-True ($postWithCover.Body -match [regex]::Escape("$imageBase-300x200.png 300w")) "封面 srcset 含 medium 候选"
    }

    # 13. 图片旋转 90°：宽高互换、派生档重建（旋转后宽 800 < large 的 1024，故 large 不再生成，
    # 与 WP `image_resize_dimensions()`「不放大」口径一致）
    $rotate = Submit-Form "/admin/media/$imageAttachmentId/rotate" @{ degrees = "90" }
    Assert-True ($rotate.Status -eq 303) "旋转 90° 返回 303 跳转（实际 $($rotate.Status)）"

    $rotatedPage = Get-AdminPage "/admin/media/$imageAttachmentId/edit"
    Assert-True ($rotatedPage.Body -match '尺寸：800 × 1200 像素') "旋转后编辑页尺寸为 800 × 1200"
    Assert-True ($rotatedPage.Body -match 'medium_large：768 × 1152 像素') "旋转后 medium_large 派生档为 768 × 1152"
    Assert-True (-not ($rotatedPage.Body -match '<li>large：')) "旋转后窄边 800 小于 1024，large 档不再生成（不放大）"

    $rotatedMeta = Get-Text "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$imageAttachmentId AND meta_key='_wp_attachment_metadata';"
    Assert-True ($rotatedMeta -match '"width":800') "元数据回写 width=800"
    Assert-True ($rotatedMeta -match '"height":1200') "元数据回写 height=1200"
    Assert-True ($rotatedMeta -match '768x1152') "元数据派生档已按旋转后尺寸重建"

    $rotatedFile = Join-Path (Join-Path $UploadDir $attachmentDir) "$imageBase-768x1152.png"
    Assert-True (Test-Path -LiteralPath $rotatedFile) "旋转后 medium_large 派生文件已落盘（$imageBase-768x1152.png）"

    $rotatedPageHtml = Get-Raw "/attachment/$imageAttachmentId"
    Assert-True ($rotatedPageHtml.Body -match [regex]::Escape("$imageBase.png 800w")) "旋转后 srcset 原图候选宽度更新为 800w"

    $badRotate = Submit-Form "/admin/media/$imageAttachmentId/rotate" @{ degrees = "45" }
    Assert-True ($badRotate.Status -eq 400) "非法角度 45° 返回 400（实际 $($badRotate.Status)）"

    $docRotate = Submit-Form "/admin/media/$documentAttachmentId/rotate" @{ degrees = "90" }
    Assert-True ($docRotate.Status -eq 400) "非图片附件旋转返回 400（实际 $($docRotate.Status)）"
} finally {
    # 14. 清理：封面回退、附件记录与物理文件删除、user_pass 回退
    if ($coverPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$coverPostId AND meta_key='_thumbnail_id';" | Out-Null
        foreach ($row in $coverBackupRows) {
            if ([string]::IsNullOrWhiteSpace($row)) { continue }
            $parts = $row -split "`t"
            if ($parts.Count -lt 2) { continue }
            $value = $parts[1].Replace("'", "''")
            Invoke-MysqlSql "INSERT INTO ${TablePrefix}postmeta (post_id, meta_key, meta_value) VALUES ($coverPostId, '_thumbnail_id', '$value');" | Out-Null
        }
    }
    foreach ($id in @($imageAttachmentId, $documentAttachmentId)) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$id;" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
        }
    }
    if ($imageBase) {
        $dirPath = Join-Path $UploadDir $attachmentDir
        if (Test-Path -LiteralPath $dirPath) {
            Get-ChildItem -LiteralPath $dirPath -Filter "$imageBase*" -File | Remove-Item -Force -ErrorAction SilentlyContinue
        }
    }
    if ($documentAttachmentId -gt 0) {
        $docFile = Get-Text "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$documentAttachmentId AND meta_key='_wp_attached_file';"
        if ($docFile) {
            $docAbs = Join-Path $UploadDir ($docFile -replace '/', [System.IO.Path]::DirectorySeparatorChar)
            if (Test-Path -LiteralPath $docAbs) { Remove-Item -LiteralPath $docAbs -Force -ErrorAction SilentlyContinue }
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    if (Test-Path -LiteralPath $pngPath) { Remove-Item -LiteralPath $pngPath -Force -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $txtPath) { Remove-Item -LiteralPath $txtPath -Force -ErrorAction SilentlyContinue }
}

# 15. 基线回退核验
$residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID IN ($imageAttachmentId, $documentAttachmentId);"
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
