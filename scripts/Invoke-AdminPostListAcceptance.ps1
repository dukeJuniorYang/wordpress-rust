<#
.SYNOPSIS
  真实 MySQL 库上的后台文章列表 LIMIT/OFFSET 分页、总数计数与导航回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：后台文章 API 返回 401，后台页面 303 跳登录页；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 分页元字段：GET /admin/api/posts 返回 total / page / per_page / total_pages，posts 为当前页条目；
    4. 跨页不重复：第一页取满每页条数，第二页为剩余条目，两页 ID 不重叠；
    5. 状态过滤：?status=draft / ?status=trash 的 total 与 SQL 基线一致；
    6. 后台页面：/admin/posts 渲染总数与分页导航，翻页链接保留类型 / 状态参数；
    7. 清理：临时文章回收站后永久删除，计数回退基线；结束回退 user_pass 占位符。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminPostListAcceptance.ps1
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
    [int]$TempPostCount = 8,
    [string]$MarkerSlugPrefix = "acceptance-post-paging-"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$createdPostIds = New-Object System.Collections.Generic.List[int64]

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

# 2. 未登录拦截
try {
    $anon = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/posts"
    Assert-True $false "未登录访问 /admin/api/posts 应返回 401，实际 $($anon.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问后台文章 API 返回 401（实际 $code）"
}

try {
    $anonPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts" -MaximumRedirection 0
    Assert-True $false "未登录访问 /admin/posts 应跳转，实际 $($anonPage.StatusCode)"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303 -and $location -eq "/admin/login") "未登录访问后台文章页 303 跳 /admin/login（实际 $code -> $location）"
}

# 3. SQL 基线：全部文章 / 草稿 / 回收站计数
$baselineAll = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselineDraft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='draft';"
$baselineTrash = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post' AND post_status='trash';"
Write-Host "基线：全部 $baselineAll，草稿 $baselineDraft，回收站 $baselineTrash"

# 4. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录并保存会话 Cookie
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

    # 6. 造临时文章，使总数跨过单页阈值（每页 10 条）
    for ($i = 0; $i -lt $TempPostCount; $i++) {
        $payload = @{
            title          = "分页临时文章$i"
            content        = "分页回归脚本生成的临时正文$i"
            excerpt        = ""
            slug           = "$MarkerSlugPrefix$i"
            status         = "publish"
            post_type      = "post"
            comment_status = "open"
            terms          = @()
        }
        $created = Post-Json "/admin/api/posts/new" $payload
        Assert-True ($created.id -gt 0) "临时文章 $i 新建返回 ID（id=$($created.id)）"
        $createdPostIds.Add([int64]$created.id)
    }

    $expectedTotal = $baselineAll + $TempPostCount

    # 7. 第一页：分页元字段与 SQL 基线一致
    $page1 = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($page1.total -eq $expectedTotal) "第一页 total 与预期一致（$($page1.total) / $expectedTotal）"
    Assert-True ($page1.page -eq 1) "第一页 page=1（实际 $($page1.page)）"
    Assert-True ($page1.per_page -eq 10) "第一页 per_page=10（实际 $($page1.per_page)）"
    Assert-True ($page1.total_pages -ge 2) "第一页 total_pages>=2（实际 $($page1.total_pages)）"
    Assert-True ($page1.posts.Count -eq [Math]::Min(10, $expectedTotal)) "第一页条目数=$([Math]::Min(10, $expectedTotal))（实际 $($page1.posts.Count)）"

    # 8. 第二页：剩余条目，且与第一页 ID 不重叠
    $page2Url = "$BaseUrl/admin/api/posts?paged=2"
    $page2 = Invoke-RestMethod -UseBasicParsing $page2Url -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($page2.total -eq $expectedTotal) "第二页 total 与第一页一致（$($page2.total) / $expectedTotal）"
    Assert-True ($page2.page -eq 2) "第二页 page=2（实际 $($page2.page)）"
    $expectedPage2 = $expectedTotal - 10
    Assert-True ($page2.posts.Count -eq $expectedPage2) "第二页条目数=$expectedPage2（实际 $($page2.posts.Count)）"
    $ids1 = @($page1.posts | ForEach-Object { $_.id })
    $overlap = @($page2.posts | Where-Object { $ids1 -contains $_.id })
    Assert-True ($overlap.Count -eq 0) "两页文章 ID 不重叠（重叠 $($overlap.Count) 条）"

    # 9. 状态过滤计数与 SQL 基线一致
    $draftList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts?status=draft" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($draftList.total -eq $baselineDraft) "草稿过滤 total 与 SQL 基线一致（$($draftList.total) / $baselineDraft）"
    $draftBad = @($draftList.posts | Where-Object { $_.status -ne "draft" })
    Assert-True ($draftBad.Count -eq 0) "草稿过滤结果均为 draft 状态"

    $trashList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/posts?status=trash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($trashList.total -eq $baselineTrash) "回收站过滤 total 与 SQL 基线一致（$($trashList.total) / $baselineTrash）"

    # 10. 后台页面渲染：总数与分页导航
    $htmlPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($htmlPage.StatusCode -eq 200) "后台文章页面 200"
    Assert-True ($htmlPage.Content -match "共 $expectedTotal 条") "后台页面展示总数（共 $expectedTotal 条）"
    Assert-True ($htmlPage.Content -match '/admin/posts\?paged=2') "第一页页面含第二页翻页链接"

    $htmlPage2 = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts?paged=2" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($htmlPage2.StatusCode -eq 200) "后台文章第二页 200"
    Assert-True ($htmlPage2.Content -match '/admin/posts\?paged=1') "第二页页面含上一页链接"

    # 11. 页码越界：WP `set_pagination_args()` 的 302 回末页（筛选条件随行）
    $overflowStatus = $null
    $overflowLocation = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/admin/posts?paged=99&status=draft" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    } catch {
        $overflowStatus = $_.Exception.Response.StatusCode.value__
        $overflowLocation = "$($_.Exception.Response.Headers.Location)"
    }
    Assert-True ($overflowStatus -eq 302) "越界页码返回 302（实际 $overflowStatus）"
    Assert-True ($overflowLocation -match '^/admin/posts\?paged=\d+&status=draft$') "越界跳转到末页并保留筛选（实际 $overflowLocation）"
} finally {
    # 12. 清理：回收站后永久删除临时文章，兜底 SQL 清除残留
    foreach ($id in $createdPostIds) {
        try {
            Post-Json "/admin/api/posts/$id/trash" @{} | Out-Null
        } catch { }
        try {
            Post-Json "/admin/api/posts/$id/delete" @{} | Out-Null
        } catch { }
    }
    try {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%';" | Out-Null
    } finally {
        if ($originalHash) {
            $escapedOriginal = $originalHash.Replace("'", "''")
            Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
        }
    }
}

# 13. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselineAll) "文章数量回退基线（基线 $baselineAll，当前 $postsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
