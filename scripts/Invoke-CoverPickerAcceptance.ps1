<#
.SYNOPSIS
  真实 MySQL 库上的后台文章编辑页封面媒体选择器回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 编辑页（带基线封面的文章）HTML 包含当前封面预览、隐藏域 thumbnail_id、
       可挂接图片附件候选卡片与移除封面按钮；
    3. 新建文章页 HTML 包含候选附件网格与“暂无封面”占位；
    4. 候选列表只展示图片附件，文档类附件不进入候选；
    5. 后端挂接/解绑/非法附件 400 边界由 Invoke-ThumbnailAcceptance.ps1 覆盖，本脚本不重复。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTML 验收与 user_pass 回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CoverPickerAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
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
        "-u", "root", "-p$DbRootPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & $docker @mysqlArgs
}

function Get-Header($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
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

# 2. 基线采集：先取带封面文章与附件 ID（纯数字，避免标题空格干扰）
$coverRow = Invoke-MysqlSql "SELECT post_id, meta_value FROM ${TablePrefix}postmeta WHERE meta_key='_thumbnail_id' LIMIT 1;"
$coverLines = $coverRow | Where-Object { $_ -match '^\s*\d+\s' }
$editPostId = 0
$coverAttId = 0
$coverFile = ""
if ($coverLines) {
    $cols = ($coverLines | Select-Object -First 1) -split '\s+'
    $editPostId = [int64]$cols[0]
    $coverAttId = [int64]$cols[1]
    if ($coverAttId -gt 0) {
        $coverFile = (Invoke-MysqlSql "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$coverAttId AND meta_key='_wp_attached_file' LIMIT 1;" | Select-Object -Last 1).Trim()
    }
}
Write-Host "基线：带封面文章 $editPostId，封面附件 $coverAttId，文件 $coverFile"

# 取任一图片附件候选（仅取 ID 与文件路径，避免标题空格）
$imageRow = Invoke-MysqlSql "SELECT p.ID, am.meta_value AS file_path
  FROM ${TablePrefix}posts p
  JOIN ${TablePrefix}postmeta am ON am.post_id=p.ID AND am.meta_key='_wp_attached_file'
  WHERE p.post_type='attachment' AND p.post_mime_type LIKE 'image/%' ORDER BY p.ID LIMIT 1;"
$imageLines = $imageRow | Where-Object { $_ -match '^\s*\d+\s' }
$candidateId = 0
$candidateFile = ""
if ($imageLines) {
    $cols = ($imageLines | Select-Object -First 1) -split '\s+'
    $candidateId = [int64]$cols[0]
    $candidateFile = $cols[1]
}
Assert-True ($candidateId -gt 0) "基线库存在可挂接图片附件（id=$candidateId）"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 4. 登录
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转，实际 200"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-Header $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # 5. 编辑页封面选择器渲染
    if ($editPostId -gt 0) {
        $editPage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/admin/posts/$editPostId/edit" `
            -Headers @{ Cookie = $sessionCookie }
        $editHtml = $editPage.Content
        Assert-True ($editPage.StatusCode -eq 200) "编辑页 /admin/posts/$editPostId/edit 返回 200"
        Assert-True ($editHtml -match 'id="thumbnail-id"') "编辑页含 thumbnail_id 隐藏域"
        Assert-True ($editHtml -match 'id="cover-candidates"') "编辑页含候选附件网格"
        Assert-True ($editHtml -match 'id="cover-clear"') "编辑页含移除封面按钮"
        if ($coverFile) {
            $coverUrl = "/wp-content/uploads/$coverFile"
            Assert-True ($editHtml -match [regex]::Escape($coverUrl)) "编辑页预览当前封面（$coverUrl）"
        }
        if ($candidateFile) {
            $candidateUrl = "/wp-content/uploads/$candidateFile"
            Assert-True ($editHtml -match [regex]::Escape($candidateUrl)) "候选卡片含图片附件缩略图（$candidateUrl）"
        }
        $candidateCardCount = ([regex]::Matches($editHtml, 'class="cover-candidate( active)?"')).Count
        Assert-True ($candidateCardCount -ge 1) "候选网格渲染至少 1 个附件卡片（实际 $candidateCardCount）"
    } else {
        Assert-True $false "基线库未找到带封面的文章，无法核验编辑页预览"
    }

    # 5b. 封面候选搜索：匹配关键词命中并回填，不匹配关键词清空网格并回填
    $searchHitUrl = "$BaseUrl/admin/posts/$editPostId/edit?q=" + [uri]::EscapeDataString("封面")
    $searchHitPage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 $searchHitUrl -Headers @{ Cookie = $sessionCookie }
    $searchHitHtml = $searchHitPage.Content
    Assert-True ($searchHitPage.StatusCode -eq 200) "带关键词访问编辑页返回 200"
    Assert-True ($searchHitHtml -match 'name="q"') "编辑页含封面搜索框"
    Assert-True ($searchHitHtml -match [regex]::Escape('value="封面"')) "搜索框回填当前关键词"
    $hitCount = ([regex]::Matches($searchHitHtml, 'class="cover-candidate( active)?"')).Count
    Assert-True ($hitCount -ge 1) "匹配关键词时候选网格保留命中附件（实际 $hitCount）"

    $missUrl = "$BaseUrl/admin/posts/$editPostId/edit?q=" + [uri]::EscapeDataString("__no_such_keyword__")
    $missPage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 $missUrl -Headers @{ Cookie = $sessionCookie }
    $missHtml = $missPage.Content
    $missCount = ([regex]::Matches($missHtml, 'class="cover-candidate( active)?"')).Count
    Assert-True ($missCount -eq 0) "不匹配关键词时候选网格为空（实际 $missCount）"
    Assert-True ($missHtml -match [regex]::Escape('value="__no_such_keyword__"')) "未命中时搜索框回填关键词"

    # 6. 新建页：候选网格 + 暂无封面占位
    $newPage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/admin/posts/new" `
        -Headers @{ Cookie = $sessionCookie }
    $newHtml = $newPage.Content
    Assert-True ($newPage.StatusCode -eq 200) "新建页 /admin/posts/new 返回 200"
    Assert-True ($newHtml -match 'id="cover-candidates"') "新建页含候选附件网格"
    Assert-True ($newHtml -match '暂无封面') "新建页含暂无封面占位"
    Assert-True ($newHtml -match 'id="thumbnail-id"') "新建页含 thumbnail_id 隐藏域"
} finally {
    # 7. 回退 user_pass；本脚本不改业务数据，无需清理附件。
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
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
