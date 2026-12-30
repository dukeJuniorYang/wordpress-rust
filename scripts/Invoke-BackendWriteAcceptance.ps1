<#
.SYNOPSIS
  真实 MySQL 库上的后台文章 / 术语 / 设置写链路回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 文章：新建草稿 → 后台列表可查 → 更新为已发布 → 不存在文章更新返回 404；
    3. 术语：新建标签 → 同 taxonomy 同名复用同一 term_id → 更新 → 删除 → 不存在删除 404；默认分类拒绝删除返回 400；
    4. 设置：读取基线 → 改动并保存 → 回读命中 → 回退基线；
    5. 清理：删除测试文章与关系、残留测试术语、设置回退、user_pass 写回占位符，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-BackendWriteAcceptance.ps1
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
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdPostId = 0
$createdTermId = 0
$sessionCookie = $null
$settingsBaseline = $null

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

# 5. 文章写链路
$postPayload = @{
    title       = "回归临时文章"
    content     = "回归脚本生成的临时正文"
    excerpt     = "回归临时摘要"
    slug        = "acceptance-temp-post"
    status      = "draft"
    post_type   = "post"
    comment_status = "open"
    terms       = @()
}
$created = Post-Json "/admin/api/posts/new" $postPayload
Assert-True ($created.id -gt 0) "新建文章返回 201 与 ID（id=$($created.id)）"
$createdPostId = [int64]$created.id

$adminPosts = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers @{ Cookie = $sessionCookie }
$postExists = $adminPosts.posts | Where-Object { $_.id -eq $createdPostId }
Assert-True ($null -ne $postExists) "新建文章出现在后台列表"

$updatePayload = @{
    title       = "回归临时文章（已更新）"
    content     = "更新后的临时正文"
    excerpt     = "更新后的摘要"
    slug        = "acceptance-temp-post"
    status      = "publish"
    post_type   = "post"
    comment_status = "closed"
    terms       = @()
}
$updated = Post-Json "/admin/api/posts/$createdPostId/edit" $updatePayload
Assert-True ($updated.status -eq "updated") "更新文章返回 updated（id=$($updated.id)）"

try {
    $missing = Post-Json "/admin/api/posts/999999/edit" $updatePayload
    Assert-True $false "不存在文章更新应 404，实际 $($missing)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在文章更新返回 404（实际 $code）"
}

# 6. 术语写链路
$termPayload = @{
    name        = "回归临时标签"
    slug        = "acceptance-temp-tag"
    taxonomy    = "post_tag"
    description = "回归脚本临时标签"
    parent_id   = 0
}
$createdTerm = Post-Json "/admin/api/terms/new" $termPayload
Assert-True ($createdTerm.id -gt 0) "新建标签返回 201 与 ID（id=$($createdTerm.id)）"
$createdTermId = [int64]$createdTerm.id

# 同名复用：同 taxonomy 再次提交应返回同一 term_id，不新增
$reuse = Post-Json "/admin/api/terms/new" $termPayload
Assert-True ($reuse.id -eq $createdTermId) "同 taxonomy 同名复用已有 term_id（返回 id=$($reuse.id)，基线 id=$createdTermId）"

$updateTermPayload = @{
    name        = "回归临时标签（已更新）"
    slug        = "acceptance-temp-tag"
    taxonomy    = "post_tag"
    description = "更新后的标签描述"
    parent_id   = 0
}
$updatedTerm = Post-Json "/admin/api/terms/$createdTermId/edit" $updateTermPayload
Assert-True ($updatedTerm.status -eq "updated") "更新标签返回 updated"

$termList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/terms?taxonomy=post_tag" -Headers @{ Cookie = $sessionCookie }
$termExists = $termList.terms | Where-Object { $_.id -eq $createdTermId }
Assert-True ($null -ne $termExists) "更新后标签在后台列表中"
Assert-True ($termExists.count -eq 0) "未关联文章的新标签计数为 0（实际 $($termExists.count)）"

$deletedTerm = Post-Json "/admin/api/terms/$createdTermId/delete" @{}
Assert-True ($deletedTerm.status -eq "deleted") "删除标签返回 deleted"
$createdTermId = 0

# 默认分类删除保护：被 default_category 指向的分类拒绝删除，返回 400
$settingsNow = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
$defaultCatId = [int64]$settingsNow.default_category
Assert-True ($defaultCatId -gt 0) "读取到默认分类 ID（id=$defaultCatId）"
try {
    $defaultDelete = Post-Json "/admin/api/terms/$defaultCatId/delete" @{}
    Assert-True $false "默认分类删除应 400，实际 $($defaultDelete)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 400) "默认分类删除返回 400（实际 $code）"
}

try {
    $missingTerm = Post-Json "/admin/api/terms/999999/delete" @{}
    Assert-True $false "不存在标签删除应 404，实际 $($missingTerm)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 404) "不存在标签删除返回 404（实际 $code）"
}

# 7. 设置读写链路
$settingsBaseline = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
Assert-True ($null -ne $settingsBaseline.title) "读取设置基线成功"

$settingsPatch = [ordered]@{
    title                 = $settingsBaseline.title
    tagline               = $settingsBaseline.tagline
    home                  = $settingsBaseline.home
    site_url              = $settingsBaseline.site_url
    posts_per_page        = 8
    permalink_structure   = $settingsBaseline.permalink_structure
    category_base         = $settingsBaseline.category_base
    tag_base              = $settingsBaseline.tag_base
    timezone_string       = $settingsBaseline.timezone_string
    gmt_offset            = $settingsBaseline.gmt_offset
    date_format           = $settingsBaseline.date_format
    time_format           = $settingsBaseline.time_format
    comments_per_page     = 25
    comment_order         = "desc"
    thread_comments       = $false
    thread_comments_depth  = 3
    show_on_front         = $settingsBaseline.show_on_front
    page_on_front         = $settingsBaseline.page_on_front
    page_for_posts        = $settingsBaseline.page_for_posts
    admin_email           = $settingsBaseline.admin_email
    default_category      = $settingsBaseline.default_category
    page_for_privacy_policy = $settingsBaseline.page_for_privacy_policy
    blog_public           = $settingsBaseline.blog_public
    default_comment_status = $settingsBaseline.default_comment_status
    thumbnail_size_w      = $settingsBaseline.thumbnail_size_w
    thumbnail_size_h      = $settingsBaseline.thumbnail_size_h
}
$saved = Post-Json "/admin/api/settings" $settingsPatch
Assert-True ($saved.status -eq "saved") "保存设置返回 saved"

$settingsAfter = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
Assert-True ($settingsAfter.posts_per_page -eq 8 -and $settingsAfter.comments_per_page -eq 25 -and $settingsAfter.comment_order -eq "desc") "设置回读命中改动（每页 $($settingsAfter.posts_per_page) / 评论 $($settingsAfter.comments_per_page) / 排序 $($settingsAfter.comment_order)）"

# 8. 清理：文章、残留术语、设置回退、user_pass 回退
try {
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Out-Null
    }
    if ($createdTermId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id IN (SELECT term_taxonomy_id FROM ${TablePrefix}term_taxonomy WHERE term_id=$createdTermId);" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_taxonomy WHERE term_id=$createdTermId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE term_id=$createdTermId AND NOT EXISTS (SELECT 1 FROM ${TablePrefix}term_taxonomy tt WHERE tt.term_id=$createdTermId);" | Out-Null
    }
    # 兜底：清理任何残留的临时文章 / 标签
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='acceptance-temp-post');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='acceptance-temp-post';" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id IN (SELECT tt.term_taxonomy_id FROM ${TablePrefix}term_taxonomy tt JOIN ${TablePrefix}terms t ON tt.term_id=t.term_id WHERE t.slug='acceptance-temp-tag');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_taxonomy WHERE term_id IN (SELECT term_id FROM ${TablePrefix}terms WHERE slug='acceptance-temp-tag');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE slug='acceptance-temp-tag' AND NOT EXISTS (SELECT 1 FROM ${TablePrefix}term_taxonomy tt WHERE tt.term_id=${TablePrefix}terms.term_id);" | Out-Null

    # 设置回退基线
    if ($null -ne $settingsBaseline) {
        $restore = [ordered]@{
            title                 = $settingsBaseline.title
            tagline               = $settingsBaseline.tagline
            home                  = $settingsBaseline.home
            site_url              = $settingsBaseline.site_url
            posts_per_page        = $settingsBaseline.posts_per_page
            permalink_structure   = $settingsBaseline.permalink_structure
            category_base         = $settingsBaseline.category_base
            tag_base              = $settingsBaseline.tag_base
            timezone_string       = $settingsBaseline.timezone_string
            gmt_offset            = $settingsBaseline.gmt_offset
            date_format           = $settingsBaseline.date_format
            time_format           = $settingsBaseline.time_format
            comments_per_page     = $settingsBaseline.comments_per_page
            comment_order         = $settingsBaseline.comment_order
            thread_comments       = $settingsBaseline.thread_comments
            thread_comments_depth = $settingsBaseline.thread_comments_depth
            show_on_front         = $settingsBaseline.show_on_front
            page_on_front         = $settingsBaseline.page_on_front
            page_for_posts        = $settingsBaseline.page_for_posts
            admin_email           = $settingsBaseline.admin_email
            default_category      = $settingsBaseline.default_category
            page_for_privacy_policy = $settingsBaseline.page_for_privacy_policy
            blog_public           = $settingsBaseline.blog_public
            default_comment_status = $settingsBaseline.default_comment_status
            thumbnail_size_w      = $settingsBaseline.thumbnail_size_w
            thumbnail_size_h      = $settingsBaseline.thumbnail_size_h
        }
        Post-Json "/admin/api/settings" $restore | Out-Null
    }
} finally {
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 9. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$termsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
$taxAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy;"
$relAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($termsAfter -eq $baselineTerms) "术语数量回退基线（基线 $baselineTerms，当前 $termsAfter）"
Assert-True ($taxAfter -eq $baselineTax) "分类法数量回退基线（基线 $baselineTax，当前 $taxAfter）"
Assert-True ($relAfter -eq $baselineRel) "关系数量回退基线（基线 $baselineRel，当前 $relAfter）"

$settingsRestored = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers @{ Cookie = $sessionCookie }
Assert-True ($settingsRestored.posts_per_page -eq $settingsBaseline.posts_per_page) "设置回退基线（posts_per_page 恢复 $($settingsRestored.posts_per_page)）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
