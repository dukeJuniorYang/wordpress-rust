<#
.SYNOPSIS
  真实 MySQL 库上的非图片受控文档（TXT/CSV/PDF 等）上传落库回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 上传一个受控 .txt 文档；
    3. API 返回 MIME 为 text/plain、宽高 0、无缩略图/派生档，文件落盘为 .txt；
    4. 库内 `_wp_attachment_metadata` 的 width/height=0、sizes 为空、filesize=字节数；
    5. 静态访问上传文件返回正确 MIME；
    6. 不受控扩展名（.exe）被拒绝（400）；
    7. 清理临时附件记录、postmeta、原文件，user_pass 回退基线。

  口径：文档不解码图片、不生成宽高与派生档；MIME 按扩展名白名单映射，不校验文档魔数。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaDocumentAcceptance.ps1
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

$docContent = "这是一份文档回归测试占位内容。`r`nLine 2: 受控文档旁路。"
$docPath = Join-Path $env:TEMP "wp-media-document.txt"
[System.IO.File]::WriteAllText($docPath, $docContent, [System.Text.Encoding]::UTF8)
$docBytes = [System.IO.File]::ReadAllBytes($docPath)
$exePath = Join-Path $env:TEMP "wp-media-payload.exe"
[System.IO.File]::WriteAllBytes($exePath, [byte[]](0x4D, 0x5A, 0x00, 0x00, 0x70, 0x61, 0x79, 0x6C, 0x6F, 0x61, 0x64))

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

    # 4. 上传受控 TXT 文档
    $upload = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = "文档回归占位说明"
        alt   = ""
        file  = Get-Item $docPath
    }
    Assert-True ($upload.id -gt 0) "上传成功返回新附件 ID（id=$($upload.id)）"
    $createdAttachmentId = [int64]$upload.id
    $createdAttachmentFile = $upload.item.file_path
    Assert-True ($upload.item.mime_type -eq "text/plain") "MIME 为 text/plain（实际 $($upload.item.mime_type)）"
    Assert-True ($upload.item.file_path.EndsWith(".txt")) "落盘文件后缀为 .txt（实际 $($upload.item.file_path)）"
    Assert-True ($upload.item.width -eq 0 -and $upload.item.height -eq 0) "文档宽高为 0（实际 $($upload.item.width)×$($upload.item.height)）"
    Assert-True ($null -eq $upload.item.thumbnail_file) "文档不生成缩略图派生档"

    # 5. 库内 metadata 核验
    $metaRaw = Get-MetadataJson $createdAttachmentId
    Assert-True (-not [string]::IsNullOrEmpty($metaRaw)) "库内写入 _wp_attachment_metadata"
    $meta = $metaRaw | ConvertFrom-Json
    Assert-True ([int]$meta.width -eq 0 -and [int]$meta.height -eq 0) "metadata width/height=0（实际 $($meta.width)×$($meta.height)）"
    $sizeCount = @($meta.sizes.PSObject.Properties).Count
    Assert-True ($sizeCount -eq 0) "metadata sizes 为空（实际 $sizeCount 档）"
    Assert-True ([int64]$meta.filesize -eq $docBytes.Length) "filesize=文档字节数（实际 $($meta.filesize)，期望 $($docBytes.Length)）"

    # 6. 静态访问返回正确 MIME
    $staticUrl = "$BaseUrl/wp-content/uploads/$($createdAttachmentFile)"
    try {
        $static = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 $staticUrl
        $ctype = if ($static.Headers.ContainsKey("Content-Type")) { ($static.Headers["Content-Type"] | Select-Object -First 1) } else { $null }
        Assert-True ($static.StatusCode -eq 200) "静态访问文档返回 200"
        Assert-True ($ctype -like "text/plain*") "静态访问 MIME 为 text/plain（实际 $ctype）"
    } catch {
        Assert-True $false "静态访问文档失败：$($_.Exception.Message)"
    }

    # 7. 不受控扩展名应被拒绝（400）
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
            title = "不受控类型"
            file  = Get-Item $exePath
        } | Out-Null
        Assert-True $false "不受控扩展名 .exe 应被拒绝"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "不受控扩展名 .exe 返回 400（实际 $code）"
    }
} finally {
    # 8. 清理临时附件记录、postmeta、原文件，回退 user_pass。
    if ($createdAttachmentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdAttachmentId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdAttachmentId;" | Out-Null
    }
    if ($createdAttachmentFile) {
        $origAbs = Join-Path $UploadDir ($createdAttachmentFile -replace '/', '\')
        if (Test-Path $origAbs) { Remove-Item $origAbs -Force }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    Remove-Item $docPath -Force -ErrorAction SilentlyContinue
    Remove-Item $exePath -Force -ErrorAction SilentlyContinue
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
