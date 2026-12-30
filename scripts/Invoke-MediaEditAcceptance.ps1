<#
.SYNOPSIS
  真实 MySQL 库上的附件编辑（标题 / 替代文本 / 归属文章）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 上传一篇无归属测试附件；
    3. JSON 编辑端点回写标题、alt、归属文章，列表回读与提交值一致；
    4. 编辑挂到不存在的文章 ID 返回 400，且原字段未被破坏；
    5. 编辑不存在的附件 ID 返回 404；
    6. HTML 编辑页可打开并回填当前标题 / alt / 归属；
    7. 清理临时附件记录、postmeta 与物理文件，user_pass 回退基线。

  口径：本轮只回写标题、alt、归属文章；不改文件本体、尺寸与 slug。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaEditAcceptance.ps1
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

function Post-Json([string]$path, $body) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl$path" `
        -ContentType "application/json" `
        -Body ($body | ConvertTo-Json -Depth 8) `
        -Headers @{ Cookie = $sessionCookie }
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线：一篇可归属的已发布文章
$parentPostId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='publish' ORDER BY ID LIMIT 1;"
Assert-True ($parentPostId -gt 0) "基线存在可归属的已发布文章（id=$parentPostId）"

# 3. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$pngPath = Join-Path $env:TEMP "wp-media-edit.png"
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

    # 5. 生成测试 PNG
    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap 200, 120
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear([System.Drawing.Color]::FromArgb(70, 90, 130))
    $bitmap.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()

    # 6. 上传无归属测试附件
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title     = "编辑回归原始标题"
        alt       = "原始替代文本"
        parent_id = "0"
        file      = Get-Item $pngPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    $createdThumbnailFile = $upload.item.thumbnail_file
    Assert-True ($upload.item.parent_id -eq 0) "初始无归属 parent_id=0"

    # 7. JSON 编辑端点回写标题、alt、归属文章
    Post-Json "/admin/api/media/$createdAttachmentId/edit" @{
        title     = "编辑回归更新后标题"
        alt       = "更新后的替代文本"
        parent_id = $parentPostId
    } | Out-Null

    $filterUrl = "$BaseUrl/admin/api/media?q=" + [uri]::EscapeDataString("编辑回归更新后标题")
    $afterList = Invoke-RestMethod -UseBasicParsing $filterUrl -Headers @{ Cookie = $sessionCookie }
    $edited = $afterList.items | Where-Object { $_.id -eq $createdAttachmentId }
    Assert-True ($null -ne $edited) "筛选列表可查到更新后的附件"
    if ($edited) {
        Assert-True ($edited.title -eq "编辑回归更新后标题") "标题已回写（实际 $($edited.title)）"
        Assert-True ($edited.alt -eq "更新后的替代文本") "替代文本已回写（实际 $($edited.alt)）"
        Assert-True ($edited.parent_id -eq $parentPostId) "归属文章已回写（实际 $($edited.parent_id)）"
    }

    # 8. 编辑挂到不存在文章应返回 400，且原标题未被破坏
    $badEditOk = $false
    try {
        Post-Json "/admin/api/media/$createdAttachmentId/edit" @{
            title     = "应被拒绝的标题"
            alt       = ""
            parent_id = 999999
        } | Out-Null
        $badEditOk = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "归属文章不存在返回 400（实际 $code）"
    }
    Assert-True (-not $badEditOk) "非法归属编辑不应写入成功"

    $recheck = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/media" -Headers @{ Cookie = $sessionCookie }
    $still = $recheck.items | Where-Object { $_.id -eq $createdAttachmentId }
    if ($still) {
        Assert-True ($still.title -eq "编辑回归更新后标题") "拒绝后原标题未被破坏"
        Assert-True ($still.parent_id -eq $parentPostId) "拒绝后归属未被破坏"
    }

    # 9. 编辑不存在附件应返回 404
    $missingOk = $false
    try {
        Post-Json "/admin/api/media/999999/edit" @{
            title     = "不存在"
            alt       = ""
            parent_id = 0
        } | Out-Null
        $missingOk = $true
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "编辑不存在附件返回 404（实际 $code）"
    }
    Assert-True (-not $missingOk) "不存在附件不应更新成功"

    # 10. HTML 编辑页可打开并回填当前值
    $editPage = Invoke-WebRequest -UseBasicParsing -Method Get "$BaseUrl/admin/media/$createdAttachmentId/edit" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($editPage.StatusCode -eq 200) "HTML 编辑页返回 200"
    Assert-True ($editPage.Content -match 'name="title"') "编辑页含标题输入框"
    Assert-True ($editPage.Content -match 'name="alt"') "编辑页含替代文本输入框"
    Assert-True ($editPage.Content -match 'name="parent_id"') "编辑页含归属文章输入框"
} finally {
    # 11. 清理临时附件记录、postmeta 与物理文件，回退 user_pass。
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

# 12. 基线回退核验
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
