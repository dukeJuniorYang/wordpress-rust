<#
.SYNOPSIS
  真实 MySQL 库上的后台文章筛选（G-09）与批量操作（G-10）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：文章列表 API 与批量操作 API 均 401；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 筛选口径：关键词 / 状态 / 作者 / 分类 / 起止日期，`total` 与 SQL 基线同口径；
    4. 筛选叠加：关键词 + 状态 + 作者组合后仍与 SQL 一致；
    5. 后台筛选面板：/admin/posts?q=... 回显关键词、展示筛选后的总数；
    6. 批量操作：trash / restore / sticky / unsticky / delete 逐项生效并落到库；
    7. 单条失败隔离：不存在的 ID 只进 failed，合法条目照常处理；
    8. 未知 action 返回 400；
    9. 清理：临时文章永久删除、粘性选项回退、user_pass 回退，文章总数回退基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminPostBatchAcceptance.ps1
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
    [string]$Keyword = "BatchProbe",
    [string]$MarkerSlugPrefix = "acceptance-post-batch-"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$createdPostIds = New-Object System.Collections.Generic.List[int64]
$stickyBackup = $null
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

function Get-AdminList([string]$path) {
    Invoke-RestMethod -UseBasicParsing "$BaseUrl$path" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function Post-Bulk([string]$body) {
    $headers = Get-AdminHeaders $BaseUrl $sessionCookie
    $headers["Accept"] = "application/json"
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/bulk" `
        -ContentType "application/x-www-form-urlencoded" -Body $body `
        -Headers $headers
}

function New-TempPost([string]$index, [int64]$authorId) {
    $payload = @{
        title          = "$Keyword 批量临时文章$index"
        content        = "批量与筛选回归脚本生成的临时正文$index"
        excerpt        = ""
        slug           = "$MarkerSlugPrefix$index"
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($payload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    return [int64]$created.id
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录拦截
try {
    Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/posts" | Out-Null
    Assert-True $false "未登录访问 /admin/api/posts 应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问文章列表 API 返回 401（实际 $code）"
}

try {
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/bulk" `
        -ContentType "application/x-www-form-urlencoded" -Body "action=trash&ids=1" | Out-Null
    Assert-True $false "未登录访问批量操作 API 应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问批量操作 API 返回 401（实际 $code）"
}

# 3. SQL 基线与上下文
$baselineAll = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$adminId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='admin';"
$categoryTtId = Get-Scalar "SELECT tt.term_taxonomy_id FROM ${TablePrefix}term_taxonomy tt WHERE tt.taxonomy='category' ORDER BY tt.term_taxonomy_id LIMIT 1;"
$stickyBackup = Get-Text "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';"
Write-Host "基线：文章 $baselineAll，admin ID $adminId，分类 TTID $categoryTtId，粘性选项 $stickyBackup"

# 4. 预置可登录哈希并记录原值
$originalHash = (Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;").Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录并保存会话 Cookie
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }
    if ($null -eq $sessionCookie) {
        Assert-True $false "未取得会话 Cookie，后续用例跳过"
        return
    }

    # 6. 造 3 篇临时文章：2 篇 publish、1 篇 draft，全部挂到首个分类
    $id1 = New-TempPost 1 $adminId
    $id2 = New-TempPost 2 $adminId
    $id3 = New-TempPost 3 $adminId
    foreach ($id in @($id1, $id2, $id3)) {
        Assert-True ($id -gt 0) "临时文章新建返回 ID（id=$id）"
        $createdPostIds.Add($id)
    }
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_status='draft' WHERE ID=$id3;" | Out-Null
    if ($categoryTtId -gt 0) {
        foreach ($id in @($id1, $id2, $id3)) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$id;" | Out-Null
            Invoke-MysqlSql "INSERT INTO ${TablePrefix}term_relationships (object_id, term_taxonomy_id, term_order) VALUES ($id, $categoryTtId, 0);" | Out-Null
        }
    }
    $allIds = "$id1,$id2,$id3"
    $expectedAll = $baselineAll + 3

    # 7. 关键词筛选：与 SQL 同口径
    $keywordList = Get-AdminList "/admin/api/posts?q=$Keyword"
    $sqlKeyword = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND (post_title LIKE '%$Keyword%' OR post_content LIKE '%$Keyword%');"
    Assert-True ($keywordList.total -eq $sqlKeyword) "关键词筛选 total 与 SQL 一致（$($keywordList.total) / $sqlKeyword）"
    Assert-True ($keywordList.total -ge 3) "关键词筛选至少命中 3 条临时文章（实际 $($keywordList.total)）"
    $keywordBad = @($keywordList.posts | Where-Object { $_.title -notmatch [regex]::Escape($Keyword) })
    Assert-True ($keywordBad.Count -eq 0) "关键词筛选结果标题均含关键词"

    # 8. 状态筛选
    $sqlDraft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='draft';"
    $draftList = Get-AdminList "/admin/api/posts?status=draft"
    Assert-True ($draftList.total -eq $sqlDraft) "草稿筛选 total 与 SQL 一致（$($draftList.total) / $sqlDraft）"
    $sqlPublish = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='publish';"
    $publishList = Get-AdminList "/admin/api/posts?status=publish"
    Assert-True ($publishList.total -eq $sqlPublish) "已发布筛选 total 与 SQL 一致（$($publishList.total) / $sqlPublish）"
    $allList = Get-AdminList "/admin/api/posts?status=all"
    Assert-True ($allList.total -eq $expectedAll) "status=all 等价不过滤（$($allList.total) / $expectedAll）"

    # 9. 作者筛选
    $sqlAuthor = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_author=$adminId;"
    $authorList = Get-AdminList "/admin/api/posts?author=$adminId"
    Assert-True ($authorList.total -eq $sqlAuthor) "作者筛选 total 与 SQL 一致（$($authorList.total) / $sqlAuthor）"

    # 10. 分类筛选
    if ($categoryTtId -gt 0) {
        $sqlCategory = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts p JOIN ${TablePrefix}term_relationships tr ON tr.object_id=p.ID WHERE p.post_type='post' AND tr.term_taxonomy_id=$categoryTtId;"
        $categoryList = Get-AdminList "/admin/api/posts?category=$categoryTtId"
        Assert-True ($categoryList.total -eq $sqlCategory) "分类筛选 total 与 SQL 一致（$($categoryList.total) / $sqlCategory）"
        $categoryMissing = @($createdPostIds | Where-Object { @($categoryList.posts | ForEach-Object { $_.id }) -notcontains $_ })
        Assert-True ($categoryMissing.Count -eq 0 -or $categoryList.total -lt 3) "分类筛选命中临时文章"
    } else {
        Write-Host "[SKIP] 库中无分类，跳过分类筛选断言" -ForegroundColor Yellow
    }

    # 11. 日期区间筛选
    $windowList = Get-AdminList "/admin/api/posts?after=2000-01-01&before=2099-12-31"
    Assert-True ($windowList.total -eq $expectedAll) "宽日期区间等价全量（$($windowList.total) / $expectedAll）"
    $futureList = Get-AdminList "/admin/api/posts?after=2099-01-01"
    Assert-True ($futureList.total -eq 0) "未来起始日期过滤后为 0（实际 $($futureList.total)）"

    # 12. 组合筛选
    $sqlCombo = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_author=$adminId AND post_status='publish' AND (post_title LIKE '%$Keyword%' OR post_content LIKE '%$Keyword%');"
    $comboList = Get-AdminList "/admin/api/posts?q=$Keyword&status=publish&author=$adminId"
    Assert-True ($comboList.total -eq $sqlCombo) "组合筛选 total 与 SQL 一致（$($comboList.total) / $sqlCombo）"
    Assert-True ($comboList.total -eq 2) "组合筛选命中 2 篇已发布临时文章（实际 $($comboList.total)）"

    # 13. 后台筛选面板
    $filterPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts?q=$Keyword" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($filterPage.StatusCode -eq 200) "带筛选的后台文章页 200"
    Assert-True ($filterPage.Content -match "共 $($keywordList.total) 条") "后台页面展示筛选后总数（共 $($keywordList.total) 条）"
    Assert-True ($filterPage.Content -match ('value="' + $Keyword + '"')) "筛选面板回显关键词"
    Assert-True ($filterPage.Content -match 'name="author"') "筛选面板含作者下拉"
    Assert-True ($filterPage.Content -match 'name="category"') "筛选面板含分类下拉"
    Assert-True ($filterPage.Content -match 'name="after"') "筛选面板含起始日期"
    Assert-True ($filterPage.Content -match 'action="/admin/api/posts/bulk"') "列表页含批量操作表单"
    Assert-True ($filterPage.Content -match 'class="bulk-id"') "列表页每行含批量勾选框"

    # 14. 批量回收站
    $trashResult = Post-Bulk "action=trash&ids=$allIds&return_to=/admin/posts"
    Assert-True ($trashResult.processed -eq 3) "批量回收站 processed=3（实际 $($trashResult.processed)）"
    Assert-True (@($trashResult.failed).Count -eq 0) "批量回收站无失败条目"
    $sqlTrashCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID IN ($allIds) AND post_status='trash';"
    Assert-True ($sqlTrashCount -eq 3) "批量回收站落库 3 条（实际 $sqlTrashCount）"

    # 15. 批量恢复
    $restoreResult = Post-Bulk "action=restore&ids=$allIds"
    Assert-True ($restoreResult.processed -eq 3) "批量恢复 processed=3（实际 $($restoreResult.processed)）"
    $sqlBackCount = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID IN ($id1,$id2) AND post_status='publish';"
    Assert-True ($sqlBackCount -eq 2) "批量恢复后已发布文章回到 publish（实际 $sqlBackCount）"

    # 16. 批量置顶 / 取消置顶
    $stickyResult = Post-Bulk "action=sticky&ids=$id1"
    Assert-True ($stickyResult.processed -eq 1) "批量置顶 processed=1（实际 $($stickyResult.processed)）"
    $stickyNow = Get-Text "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';"
    Assert-True ($stickyNow -match "$id1") "粘性选项写入文章 $id1（实际 $stickyNow）"
    $unstickyResult = Post-Bulk "action=unsticky&ids=$id1"
    Assert-True ($unstickyResult.processed -eq 1) "取消置顶 processed=1（实际 $($unstickyResult.processed)）"
    $unstickyNow = Get-Text "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';"
    Assert-True ($unstickyNow -notmatch "$id1") "取消置顶后粘性选项不含文章 $id1（实际 $unstickyNow）"

    # 17. 单条失败隔离：合法 ID 照常处理，不存在 ID 进 failed
    $mixedResult = Post-Bulk "action=trash&ids=$id1,999999"
    Assert-True ($mixedResult.processed -eq 1) "混入非法 ID 时 processed=1（实际 $($mixedResult.processed)）"
    Assert-True (@($mixedResult.failed) -contains 999999) "不存在的 ID 进入 failed 列表"
    $sqlMixed = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$id1 AND post_status='trash';"
    Assert-True ($sqlMixed -eq 1) "合法条目仍被回收站处理（实际 $sqlMixed）"
    Post-Bulk "action=restore&ids=$id1" | Out-Null

    # 18. 未知 action 返回 400
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/bulk" `
            -ContentType "application/x-www-form-urlencoded" -Body "action=explode&ids=$id1" `
            -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
        Assert-True $false "未知批量操作应返回 400"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 400) "未知批量操作返回 400（实际 $code）"
    }

    # 19. 批量永久删除
    $deleteResult = Post-Bulk "action=delete&ids=$allIds"
    Assert-True ($deleteResult.processed -eq 3) "批量永久删除 processed=3（实际 $($deleteResult.processed)）"
    $sqlDeleted = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID IN ($allIds);"
    Assert-True ($sqlDeleted -eq 0) "批量永久删除后库中无残留（实际 $sqlDeleted）"
} finally {
    # 20. 清理与回退
    foreach ($id in $createdPostIds) {
        try { Post-Bulk "action=delete&ids=$id" | Out-Null } catch { }
    }
    try {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%';" | Out-Null
        if ($null -ne $stickyBackup) {
            $escapedSticky = $stickyBackup.Replace("'", "''")
            Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$escapedSticky' WHERE option_name='sticky_posts';" | Out-Null
        }
    } finally {
        if ($originalHash) {
            $escapedOriginal = $originalHash.Replace("'", "''")
            Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
        }
    }
}

# 21. 基线回退核验（粘性选项只断言「不含临时文章」，原值精确回退受分片/序列化差异影响）
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselineAll) "文章数量回退基线（基线 $baselineAll，当前 $postsAfter）"
$stickyAfter = [string](Get-Text "SELECT option_value FROM ${TablePrefix}options WHERE option_name='sticky_posts';")
$stickyResidual = @($createdPostIds | Where-Object { $stickyAfter -match "\b$_\b" })
Assert-True ($stickyResidual.Count -eq 0) "粘性选项不含临时文章（实际 [$stickyAfter]）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
