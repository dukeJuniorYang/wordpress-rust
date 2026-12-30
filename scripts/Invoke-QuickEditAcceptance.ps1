<#
.SYNOPSIS
  真实 MySQL 库上的文章快速编辑（T-11-6）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建临时文章，打开 `/admin/posts/{id}/quick-edit` 表单页返回 200，
       标题 / slug / 状态回显，分类与标签勾选框存在；
    3. POST `/admin/api/posts/{id}/quick-edit` 回写标题 / slug / 状态 / 归属分类标签，
       后台列表与库内关系命中改动；正文保留不被清空；
    4. 不存在文章快速编辑返回 404；归属分类 / 标签不存在返回 400；
    5. 清理临时文章与关系，回退基线文章 / 术语 / 分类法 / 关系计数，user_pass 回退占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-QuickEditAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$MarkerSlug = "acceptance-quick-edit",
    [string]$EditedSlug = "acceptance-quick-edit-edited"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdPostId = 0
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
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", "root", "-p$DbRootPassword", $DbName,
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

# 2. 基线采集
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselineTerms = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
$baselineTax = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy;"
$baselineRel = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
Write-Host "基线：文章 $baselinePosts，术语 $baselineTerms，分类法 $baselineTax，关系 $baselineRel"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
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

    # 5. 取一个既有分类与一个既有标签，用于快速编辑归属（关系列存 term_id，与种子 1:1）
    $categoryId = Get-Scalar "SELECT t.term_id FROM ${TablePrefix}term_taxonomy tt JOIN ${TablePrefix}terms t ON tt.term_id=t.term_id WHERE tt.taxonomy='category' LIMIT 1;"
    $tagId = Get-Scalar "SELECT t.term_id FROM ${TablePrefix}term_taxonomy tt JOIN ${TablePrefix}terms t ON tt.term_id=t.term_id WHERE tt.taxonomy='post_tag' LIMIT 1;"
    Assert-True ($categoryId -gt 0) "取到既有分类（id=$categoryId）"
    Assert-True ($tagId -gt 0) "取到既有标签（id=$tagId）"

    # 6. 新建临时文章
    $createPayload = @{
        title          = "快速编辑临时文章"
        content        = "快速编辑回归脚本生成的临时正文"
        excerpt        = "临时摘要"
        slug           = $MarkerSlug
        status         = "draft"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Post-Json "/admin/api/posts/new" $createPayload
    Assert-True ($created.id -gt 0) "新建文章返回 ID（id=$($created.id)）"
    $createdPostId = [int64]$created.id

    # 7. 打开快速编辑表单页
    $formPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts/$createdPostId/quick-edit" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($formPage.StatusCode -eq 200) "GET 快速编辑表单页返回 200"
    Assert-True ($formPage.Content -match "快速编辑临时文章") "表单回显原标题"
    Assert-True ($formPage.Content -match "value=`"$MarkerSlug`"") "表单回显原 slug"
    Assert-True ($formPage.Content -match "name=`"terms`" value=`"$categoryId`"") "分类勾选框存在（分类 id=$categoryId）"

    # 8. 快速编辑回写标题 / slug / 状态 / 归属
    $quickPayload = @{
        title  = "快速编辑后标题"
        slug   = $EditedSlug
        status = "publish"
        terms  = @($categoryId, $tagId)
    }
    $edited = Post-Json "/admin/api/posts/$createdPostId/quick-edit" $quickPayload
    Assert-True ($edited.status -eq "quick-edited") "快速编辑返回 quick-edited（id=$($edited.id)）"

    # 9. 后台列表回读命中改动
    $adminPosts = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
    $row = $adminPosts.posts | Where-Object { $_.id -eq $createdPostId }
    Assert-True ($null -ne $row) "快速编辑后文章仍在后台列表"
    Assert-True ($row.title -eq "快速编辑后标题") "标题回写命中（实际 $($row.title)）"
    Assert-True ($row.slug -eq $EditedSlug) "slug 回写命中（实际 $($row.slug)）"
    Assert-True ($row.status -eq "publish") "状态回写为 publish（实际 $($row.status)）"

    # 10. 库内核验：正文保留、关系挂上分类与标签
    $dbContent = (Invoke-MysqlSql "SELECT post_content FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
    Assert-True ($dbContent -eq "快速编辑回归脚本生成的临时正文") "正文保留未被清空"
    $relCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId AND term_taxonomy_id IN ($categoryId,$tagId);"
    Assert-True ($relCount -eq 2) "归属分类与标签关系落库（实际 $relCount）"

    # 11. 不存在文章快速编辑返回 404
    try {
        Post-Json "/admin/api/posts/999999/quick-edit" $quickPayload
        Assert-True $false "不存在文章快速编辑应 404"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "不存在文章快速编辑返回 404（实际 $code）"
    }

    # 12. 归属分类 / 标签不存在返回 400
    try {
        Post-Json "/admin/api/posts/$createdPostId/quick-edit" @{ title = "x"; slug = "x"; status = "draft"; terms = @(999999) }
        Assert-True $false "不存在归属术语应 400"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "不存在归属术语返回 400（实际 $code）"
    }
}
finally {
    # 13. 清理临时文章与关系
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$EditedSlug'));" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$EditedSlug');" | Out-Null

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 14. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$termsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
$taxAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy;"
$relAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($termsAfter -eq $baselineTerms) "术语数量回退基线（基线 $baselineTerms，当前 $termsAfter）"
Assert-True ($taxAfter -eq $baselineTax) "分类法数量回退基线（基线 $baselineTax，当前 $taxAfter）"
Assert-True ($relAfter -eq $baselineRel) "关系数量回退基线（基线 $baselineRel，当前 $relAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
