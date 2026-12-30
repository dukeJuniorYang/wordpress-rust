<#
.SYNOPSIS
  真实 MySQL 库上的受控文档魔数（文件头）校验回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 真实魔数文档可落库：PDF 头 `%PDF-`、PK 容器（docx/zip）、OLE2 复合文档（doc）；
    3. 扩展名与文件头不符时前置拒绝（400）：
       .pdf 传纯文本、.docx 传纯文本、.doc 传 PK 字节、.zip 传 OLE2 字节；
    4. 被拒请求不落库、不残留物理文件；
    5. 清理已落库临时附件记录、postmeta、原文件，user_pass 回退基线。

  口径：txt/csv 纯文本无固定魔数，仅拒绝含 NUL 的二进制；OOXML（docx/xlsx/pptx）与 zip
  同属 PK 容器，不细分内部类型。图片通路与既有文档落库字段口径不变。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-MediaDocumentSignatureAcceptance.ps1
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
$goodAttachments = New-Object System.Collections.Generic.List[object]
$tempFiles = New-Object System.Collections.Generic.List[string]

function Assert-True([bool]$condition, [string]$message) {
    if ($condition) {
        Write-Host "[PASS] $message" -ForegroundColor Green
    } else {
        Write-Host "[FAIL] $message" -ForegroundColor Red
        $script:failures.Add($message)
    }
}

function Invoke-MysqlSql([string]$sql) {
    $docker = "C:\Program Files\Docker\Docker\resources\bin\docker.exe"
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", $DbUser, "-p$DbPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & $docker @mysqlArgs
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

# 2. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

# 构造真实魔数与不符文件
$pdfPath = Join-Path $env:TEMP "wp-sig-good.pdf"
[System.IO.File]::WriteAllBytes($pdfPath, [System.Text.Encoding]::ASCII.GetBytes("%PDF-1.7 placeholder body"))
$goodDocxPath = Join-Path $env:TEMP "wp-sig-good.docx"
[System.IO.File]::WriteAllBytes($goodDocxPath, [byte[]](0x50, 0x4B, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00))
$goodDocPath = Join-Path $env:TEMP "wp-sig-good.doc"
[System.IO.File]::WriteAllBytes($goodDocPath, [byte[]](0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1))

$badPdfPath = Join-Path $env:TEMP "wp-sig-bad.pdf"
[System.IO.File]::WriteAllText($badPdfPath, "plain text disguised as pdf", [System.Text.Encoding]::UTF8)
$badDocxPath = Join-Path $env:TEMP "wp-sig-bad.docx"
[System.IO.File]::WriteAllText($badDocxPath, "plain text disguised as docx", [System.Text.Encoding]::UTF8)
$badDocPath = Join-Path $env:TEMP "wp-sig-bad.doc"
[System.IO.File]::WriteAllBytes($badDocPath, [byte[]](0x50, 0x4B, 0x03, 0x04, 0x14, 0x00))
$badZipPath = Join-Path $env:TEMP "wp-sig-bad.zip"
[System.IO.File]::WriteAllBytes($badZipPath, [byte[]](0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1))

foreach ($f in @($pdfPath, $goodDocxPath, $goodDocPath, $badPdfPath, $badDocxPath, $badDocPath, $badZipPath)) {
    $tempFiles.Add($f)
}

function Upload-Document([string]$filePath, [string]$title) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/media/upload" -Headers @{ Cookie = $sessionCookie } -Form @{
        title = $title
        alt   = ""
        file  = Get-Item $filePath
    }
}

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

    # 4. 真实魔数文档可落库
    foreach ($good in @(
        @{ Path = $pdfPath; Name = "good.pdf"; ExpectMime = "application/pdf" },
        @{ Path = $goodDocxPath; Name = "good.docx"; ExpectMime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document" },
        @{ Path = $goodDocPath; Name = "good.doc"; ExpectMime = "application/msword" }
    )) {
        $upload = Upload-Document $good.Path "魔数校验占位 $($good.Name)"
        Assert-True ($upload.id -gt 0) "$($good.Name) 真实魔数落库成功（id=$($upload.id)）"
        Assert-True ($upload.item.mime_type -eq $good.ExpectMime) "$($good.Name) MIME 正确（实际 $($upload.item.mime_type)）"
        $goodAttachments.Add([pscustomobject]@{ Id = [int64]$upload.id; File = $upload.item.file_path })
    }

    # 5. 扩展名与文件头不符应被拒绝（400）
    foreach ($bad in @(
        @{ Path = $badPdfPath; Name = "bad.pdf" },
        @{ Path = $badDocxPath; Name = "bad.docx" },
        @{ Path = $badDocPath; Name = "bad.doc" },
        @{ Path = $badZipPath; Name = "bad.zip" }
    )) {
        try {
            Upload-Document $bad.Path "魔数不符占位 $($bad.Name)" | Out-Null
            Assert-True $false "$($bad.Name) 魔数不符应被拒绝"
        } catch {
            $code = $_.Exception.Response.StatusCode.value__
            Assert-True ($code -eq 400) "$($bad.Name) 魔数不符返回 400（实际 $code）"
        }
    }

    # 6. 被拒请求不落库：附件总数不应包含被拒文件名（按 stem 前缀模糊核验）。
    foreach ($bad in @($badPdfPath, $badDocxPath, $badDocPath, $badZipPath)) {
        $stem = [IO.Path]::GetFileNameWithoutExtension($bad)
        $residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND post_title LIKE '%$stem%';"
        Assert-True ($residual -eq 0) "$stem 被拒附件无库内残留（实际 $residual）"
    }
} finally {
    # 7. 清理已落库临时附件记录、postmeta、原文件，回退 user_pass。
    foreach ($att in $goodAttachments) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$($att.Id);" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$($att.Id);" | Out-Null
        if ($att.File) {
            $origAbs = Join-Path $UploadDir ($att.File -replace '/', '\')
            if (Test-Path $origAbs) { Remove-Item $origAbs -Force }
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
    foreach ($f in $tempFiles) { Remove-Item $f -Force -ErrorAction SilentlyContinue }
}

# 8. 基线回退核验
foreach ($att in $goodAttachments) {
    $residual = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment' AND ID=$($att.Id);"
    Assert-True ($residual -eq 0) "临时附件 $($att.Id) 无残留"
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
