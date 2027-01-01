<#
.SYNOPSIS
  真实 MySQL 库上的多语言 slug 生成与命中回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 F2 切片（对齐 WP sanitize_title / sanitize_title_with_dashes）：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建发布态文章「中文标题回归」，空 slug 按标题生成，应得到百分号编码 slug；
    3. 新建发布态文章「Café Über」，重音字符应转写为 ASCII 等价 slug；
    4. 新建发布态文章「Привет Θύρα」，西里尔 / 希腊字符应转写为 ASCII 等价 slug；
    5. 经公开文章页 URL 访问三篇文章，均应 200 且正文包含标题；
    5. 清理临时文章及其关系、元数据，user_pass 回退占位符，基线无残留。

  口径：ASCII 字母数字小写保留；分隔符/标点转连合并去首尾；重音转 ASCII；
  其余非 ASCII 按 UTF-8 字节小写百分号编码；已合法 `%XX` 三元组保持不变。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-NonAsciiSlugAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdIds = @()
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
    Invoke-DbQuery $sql
}

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
}

function Post-Json([string]$path, $body) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl$path" `
        -ContentType "application/json" `
        -Body ($body | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function Get-SlugById([int64]$id) {
    $list = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    $row = $list.posts | Where-Object { $_.id -eq $id }
    if ($null -eq $row) { return $null }
    return $row.slug
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 基线采集
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Write-Host "基线：文章 $baselinePosts"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

# 4. 登录
try {
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    $login = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
        -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0
    Assert-True $false "登录应跳转，实际 $($login.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
    Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
    Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
    $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
}

# 5. 中文标题：空 slug 按标题生成百分号编码 slug
$payloadCn = @{
    title         = "中文标题回归"
    content       = "中文正文回归"
    excerpt       = ""
    slug          = ""
    status        = "publish"
    post_type     = "post"
    comment_status = "open"
    terms         = @()
}
$createdCn = Post-Json "/admin/api/posts/new" $payloadCn
Assert-True ($createdCn.id -gt 0) "新建中文文章返回 ID（id=$($createdCn.id)）"
$createdIds += [int64]$createdCn.id
$slugCn = Get-SlugById ([int64]$createdCn.id)
Assert-True ($null -ne $slugCn -and $slugCn -match '^%[0-9a-f%]+$') "中文标题生成小写百分号编码 slug（实际 $slugCn）"

# 6. 重音标题：重音字符转写为 ASCII 等价 slug（Café Über → cafe-uber）
$payloadAccent = @{
    title         = "Café Über"
    content       = "重音正文回归"
    excerpt       = ""
    slug          = ""
    status        = "publish"
    post_type     = "post"
    comment_status = "open"
    terms         = @()
}
$createdAccent = Post-Json "/admin/api/posts/new" $payloadAccent
Assert-True ($createdAccent.id -gt 0) "新建重音文章返回 ID（id=$($createdAccent.id)）"
$createdIds += [int64]$createdAccent.id
$slugAccent = Get-SlugById ([int64]$createdAccent.id)
Assert-True ($slugAccent -eq "cafe-uber") "重音标题转写为 ASCII slug（实际 $slugAccent）"

# 6b. 西里尔 / 希腊标题：转写为 ASCII 等价 slug（Привет Θύρα → privet-thura）
$payloadTranslit = @{
    title         = "Привет Θύρα"
    content       = "西里尔希腊正文回归"
    excerpt       = ""
    slug          = ""
    status        = "publish"
    post_type     = "post"
    comment_status = "open"
    terms         = @()
}
$createdTranslit = Post-Json "/admin/api/posts/new" $payloadTranslit
Assert-True ($createdTranslit.id -gt 0) "新建西里尔/希腊文章返回 ID（id=$($createdTranslit.id)）"
$createdIds += [int64]$createdTranslit.id
$slugTranslit = Get-SlugById ([int64]$createdTranslit.id)
Assert-True ($slugTranslit -eq "privet-thura") "西里尔/希腊标题转写为 ASCII slug（实际 $slugTranslit）"

# 7. 公开文章页：编码 slug 与 ASCII slug 均可命中
foreach ($entry in @(
    @{ slug = $slugCn; title = "中文标题回归"; label = "中文编码 slug" },
    @{ slug = $slugAccent; title = "Café Über"; label = "重音 ASCII slug" },
    @{ slug = $slugTranslit; title = "Привет Θύρα"; label = "西里尔/希腊 ASCII slug" }
)) {
    try {
        $page = Invoke-WebRequest -UseBasicParsing "$BaseUrl/posts/$($entry.slug)"
        Assert-True ($page.StatusCode -eq 200) "$($entry.label) 公开页返回 200（slug=$($entry.slug)）"
        Assert-True ($page.Content.Contains($entry.title)) "$($entry.label) 正文包含标题"
    } catch {
        Assert-True $false "$($entry.label) 公开页访问失败：$($_.Exception.Message)"
    }
}

# 8. 清理：永久删除临时文章及其关系、元数据；user_pass 回退占位符
try {
    foreach ($id in $createdIds) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_post_ID=$id;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
    }
} finally {
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 9. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
