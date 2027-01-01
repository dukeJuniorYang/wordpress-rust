<#
.SYNOPSIS
  真实 MySQL 库上的文章历史版本 / 修订（T-11-7）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建临时文章并连续更新两次，覆盖前的内容各存为一条修订快照；
    3. 编辑页「修订历史」列出两条修订，可打开修订对比页查看快照与当前版本；
    4. 库内核验：修订行 post_type='revision'、post_parent 指向主文章；修订不进前台 / 后台文章列表；
    5. 回滚到初版快照：还原前当前版本先入历史，主文章标题/正文/摘要全量回到快照；
    6. 永久删除主文章后，修订快照随主文章级联清理；
    7. 清理残留，回退基线文章 / 修订数量，user_pass 回退占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-RevisionAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$MarkerSlug = "acceptance-revision"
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
$baselineRevisions = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='revision';"
Write-Host "基线：文章 $baselinePosts，修订 $baselineRevisions"

# 2.1 采集作者显示名（修订快照复制 post_author，两侧作者一致）
$adminName = (Invoke-MysqlSql "SELECT display_name FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()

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

    # 5. 新建临时文章（初版）
    $createPayload = @{
        title          = "修订初版标题"
        content        = "修订初版正文"
        excerpt        = "初版摘要"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Post-Json "/admin/api/posts/new" $createPayload
    Assert-True ($created.id -gt 0) "新建文章返回 ID（id=$($created.id)）"
    $createdPostId = [int64]$created.id

    # 6. 连续更新两次：各留一条修订快照
    $updateOne = @{
        title          = "修订第二版标题"
        content        = "修订第二版正文"
        excerpt        = "第二版摘要"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    Post-Json "/admin/api/posts/$createdPostId/edit" $updateOne | Out-Null
    $updateTwo = @{
        title          = "修订第三版标题"
        content        = "修订第三版正文"
        excerpt        = "第三版摘要"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    Post-Json "/admin/api/posts/$createdPostId/edit" $updateTwo | Out-Null

    # 7. 库内核验两条修订，父子归属正确
    $revisionCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='revision' AND post_parent=$createdPostId;"
    Assert-True ($revisionCount -eq 2) "修订快照落库两条（实际 $revisionCount）"

    # 8. 编辑页列出修订历史
    $editPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts/$createdPostId/edit" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($editPage.StatusCode -eq 200) "GET 编辑页返回 200"
    Assert-True ($editPage.Content -match "修订历史（2）") "编辑页展示修订历史（2）"
    Assert-True ($editPage.Content -match [regex]::Escape($adminName)) "修订条目展示保存者显示名（$adminName）"
    Assert-True ($editPage.Content -match "修订 2") "最新修订条目派生为第 2 版"
    Assert-True ($editPage.Content -match "修订 1") "最早修订条目派生为第 1 版"
    Assert-True ($editPage.Content -match "最新</span>") "最新修订条目带最新徽标"

    # 9. 提取修订对比链接并打开对比页
    $linkMatch = [regex]::Match($editPage.Content, "/admin/posts/$createdPostId/revisions/(\d+)")
    Assert-True ($linkMatch.Success) "编辑页含修订对比链接"
    $revId = [int64]$linkMatch.Groups[1].Value
    $compare = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts/$createdPostId/revisions/$revId" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($compare.StatusCode -eq 200) "GET 修订对比页返回 200"
    Assert-True ($compare.Content -match "当前版本") "对比页含当前版本列"
    Assert-True ($compare.Content -match "修订快照") "对比页含修订快照列"
    Assert-True ($compare.Content -match "修订快照（第 2 版）") "对比页标注当前修订为第 2 版"
    Assert-True ($compare.Content -match "修订第三版标题") "对比页当前版本命中第三版标题"
    Assert-True ($compare.Content -match [regex]::Escape($adminName)) "对比页两侧展示保存者显示名（$adminName）"
    Assert-True ($compare.Content -match "diff-removed") "对比页含删除行高亮标记"
    Assert-True ($compare.Content -match "diff-added") "对比页含新增行高亮标记"
    Assert-True ($compare.Content -match '<del class="diff-removed">') "对比页词内删除片段 del 标记"
    Assert-True ($compare.Content -match '<ins class="diff-added">') "对比页词内新增片段 ins 标记"
    Assert-True ($compare.Content -match "还原此版本") "对比页快照侧含还原按钮"

    # 9.5 回滚到初版快照：还原前当前第三版先入历史，主文章全量回到初版内容。
    $firstRevId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_type='revision' AND post_parent=$createdPostId AND post_title='修订初版标题' ORDER BY ID ASC LIMIT 1;"
    Assert-True ($firstRevId -gt 0) "查到初版快照 ID（id=$firstRevId）"
    try {
        $restore = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/revisions/$firstRevId/restore" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -MaximumRedirection 0
        Assert-True $false "回滚应 303 跳转，实际 $($restore.StatusCode)"
    } catch {
        $restoreCode = $_.Exception.Response.StatusCode.value__
        Assert-True ($restoreCode -eq 303) "回滚快照 303 跳转（实际 $restoreCode）"
    }
    $restoredTitle = (Invoke-MysqlSql "SELECT post_title FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
    $restoredContent = (Invoke-MysqlSql "SELECT post_content FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
    $restoredExcerpt = (Invoke-MysqlSql "SELECT post_excerpt FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Select-Object -Last 1).Trim()
    Assert-True ($restoredTitle -eq "修订初版标题") "回滚后标题回到初版（$restoredTitle）"
    Assert-True ($restoredContent -eq "修订初版正文") "回滚后正文回到初版（$restoredContent）"
    Assert-True ($restoredExcerpt -eq "初版摘要") "回滚后摘要回到初版（$restoredExcerpt）"
    $revisionCountAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='revision' AND post_parent=$createdPostId;"
    Assert-True ($revisionCountAfter -eq 3) "回滚前当前版本已入历史，快照累计 3 条（实际 $revisionCountAfter）"

    # 10. 修订不进后台文章列表
    $adminPosts = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    $revisionInList = $adminPosts.posts | Where-Object { $_.post_type -eq "revision" }
    Assert-True ($null -eq $revisionInList) "修订记录未出现在后台文章列表"

    # 11. 永久删除主文章，修订级联清理
    Post-Json "/admin/api/posts/$createdPostId/delete" @{} | Out-Null
    $revisionsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='revision' AND post_parent=$createdPostId;"
    $mainAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$createdPostId;"
    Assert-True ($revisionsAfter -eq 0) "永久删除后修订快照已级联清理（实际 $revisionsAfter）"
    Assert-True ($mainAfter -eq 0) "永久删除后主文章已清理（实际 $mainAfter）"
    $createdPostId = 0
}
finally {
    # 12. 兜底清理残留（主文章与修订）
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_parent=$createdPostId OR ID=$createdPostId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 13. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$revisionsAfterAll = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='revision';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($revisionsAfterAll -eq $baselineRevisions) "修订数量回退基线（基线 $baselineRevisions，当前 $revisionsAfterAll）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
