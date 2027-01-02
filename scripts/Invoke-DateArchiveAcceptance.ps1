<#
.SYNOPSIS
  真实库上的「日期归档 / 剩余固定链接标签 / 搜索计数」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖本切片的三块能力：
    1. 日期归档：`/2027/`、`/2027/01/`、`/2027/01/02/` 的命中条件、空区间 404、非法月份 404、
       按月分页；并验证「结构优先」——`/%year%/%postname%/` 下 `/2027/1/` 形态匹配即 404，不回落归档。
    2. 固定链接标签：`%tag%` 的生成侧与访问侧、`/archives/%post_id%/` 的按 ID 解析。
    3. 搜索计数：`/api/posts?s=` 的 `total` 取全量匹配数而非本页条数（`total_pages` 因此可大于 1）。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-DateArchiveAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$MarkerSlug = "acceptance-date-archive",
    [string]$MarkerSlugOld = "acceptance-date-archive-old",
    [string]$MarkerTagSlug = "acceptance-archive-tag"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$script:restorePermalink = $null
$script:originalPerPage = $null
$script:newTagId = $null
$script:newTagTaxonomyId = $null
$script:newPostIds = @()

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

function Get-Page([string]$path) {
    return Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path"
}

function Get-PageStatus([string]$path) {
    try {
        $response = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path"
        return $response.StatusCode
    } catch {
        return $_.Exception.Response.StatusCode.value__
    }
}

function Insert-SamplePost([string]$slug, [string]$title, [string]$localDate) {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$slug';" | Out-Null
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES (1, '$localDate', '$localDate', '<p>日期归档回归样本。</p>', '$title', '', 'publish', 'open', 'closed', '$slug', '', '', '$localDate', '$localDate', '', 0, '', 0, 'post', '', 0);" | Out-Null
    $id = "$(Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$slug' LIMIT 1;" | Select-Object -Last 1)".Trim()
    if (-not [string]::IsNullOrWhiteSpace($id)) { $script:newPostIds += [int]$id }
    return $id
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

$originalPermalink = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='permalink_structure' LIMIT 1;" | Select-Object -Last 1)".Trim()
$script:restorePermalink = $originalPermalink
$script:originalPerPage = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='posts_per_page' LIMIT 1;" | Select-Object -Last 1)".Trim()

$newId = Insert-SamplePost $MarkerSlug "日期归档样本 2027-01-02" "2027-01-02 10:00:00"
$oldId = Insert-SamplePost $MarkerSlugOld "日期归档旧样本 2026-12-31" "2026-12-31 09:00:00"
Assert-True (-not [string]::IsNullOrWhiteSpace($newId)) "插入 2027-01-02 样本（ID=$newId）"
Assert-True (-not [string]::IsNullOrWhiteSpace($oldId)) "插入 2026-12-31 样本（ID=$oldId）"

try {
    # ---------- 1. 日期归档（结构 /%postname%/：单段结构，两段路径形态不匹配 -> 日期兜底）----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='10' WHERE option_name='posts_per_page';" | Out-Null

    $yearMonth = Get-Page "/2027/01/"
    Assert-True ($yearMonth.StatusCode -eq 200) "月归档 /2027/01/ 返回 200（结构 /%postname%/ 下形态不匹配时兜底）"
    Assert-True ($yearMonth.Content.Contains("日期归档样本 2027-01-02")) "月归档列出当月样本"
    Assert-True (-not $yearMonth.Content.Contains("日期归档旧样本 2026-12-31")) "月归档不含其他月份的样本"
    Assert-True ($yearMonth.Content.Contains("2027 年 1 月")) "月归档标题为「2027 年 1 月」"

    $yearMonthNoPad = Get-Page "/2027/1/"
    Assert-True ($yearMonthNoPad.StatusCode -eq 200) "月归档接受不补零形态 /2027/1/"
    Assert-True ($yearMonthNoPad.Content.Contains("日期归档样本 2027-01-02")) "不补零月归档同样列出当月样本"

    $day = Get-Page "/2027/01/02/"
    Assert-True ($day.StatusCode -eq 200) "日归档 /2027/01/02/ 返回 200"
    Assert-True ($day.Content.Contains("日期归档样本 2027-01-02")) "日归档列出当日样本"
    Assert-True (-not $day.Content.Contains("日期归档旧样本 2026-12-31")) "日归档不含其他日期的样本"
    Assert-True ($day.Content.Contains("2027 年 1 月 2 日")) "日归档标题为「2027 年 1 月 2 日」"

    $oldDay = Get-Page "/2026/12/31/"
    Assert-True ($oldDay.StatusCode -eq 200) "跨年日归档 /2026/12/31/ 返回 200"
    Assert-True ($oldDay.Content.Contains("日期归档旧样本 2026-12-31")) "跨年日归档命中旧样本"

    Assert-True ((Get-PageStatus "/2027/") -eq 404) "单段 /2027/ 在 /%postname%/ 结构下按 slug 处理并 404（与 WP 一致）"
    Assert-True ((Get-PageStatus "/2027/02/") -eq 404) "空区间 /2027/02/ 返回 404（不渲染空归档）"
    Assert-True ((Get-PageStatus "/2027/13/") -eq 404) "非法月份 /2027/13/ 返回 404"
    Assert-True ((Get-PageStatus "/2027/02/30/") -eq 404) "非法日期 /2027/02/30/ 返回 404"

    # ---------- 2. 结构优先：/%year%/%postname%/ 下 /2027/1/ 形态匹配即 404，不回落日期归档 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%year%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    Assert-True ((Get-PageStatus "/2027/1/") -eq 404) "两段结构下 /2027/1/ 形态匹配（postname=1）且无文章时 404，不兜底日期归档"
    Assert-True ((Get-PageStatus "/2027/01/") -eq 404) "两段结构下 /2027/01/ 同样 404（结构优先）"
    $twoSegPost = Get-Page "/2027/$MarkerSlug"
    Assert-True ($twoSegPost.StatusCode -eq 200) "两段结构下文章本体仍可访问（/2027/{slug}）"

    # ---------- 3. 月归档分页：同月两条样本 + 每页 1 条 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $secondId = Insert-SamplePost "$MarkerSlug-second" "日期归档样本 2027-01-20" "2027-01-20 08:00:00"
    Assert-True (-not [string]::IsNullOrWhiteSpace($secondId)) "插入同月第二条样本（ID=$secondId）"
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='1' WHERE option_name='posts_per_page';" | Out-Null
    $paged = Get-Page "/2027/01/"
    Assert-True ($paged.StatusCode -eq 200) "每页 1 条时月归档第一页返回 200"
    Assert-True ($paged.Content.Contains("日期归档样本 2027-01-20")) "第一页列出最新一条样本（按 post_date 倒序）"
    Assert-True (-not $paged.Content.Contains("日期归档样本 2027-01-02")) "第一页不含第二页的样本"
    Assert-True ($paged.Content.Contains('rel="next" href="/2027/01/page/2/"')) "分页链接走 WP 路径形态 /page/N/ 并带 rel=next"
    $paged2 = Get-Page "/2027/01/page/2/"
    Assert-True ($paged2.StatusCode -eq 200) "月归档第二页（/page/2/ 路径形态）返回 200"
    Assert-True ($paged2.Content.Contains("日期归档样本 2027-01-02")) "第二页列出较早的一条样本"
    Assert-True ($paged2.Content.Contains('rel="prev" href="/2027/01/"')) "第二页的上一页指向归档基路径"
    # 旧查询串形态保留兼容：301 到路径形态（Get-Page 默认跟随跳转，这里单独看跳转本身）。
    $legacyStatus = $null
    $legacyLocation = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/2027/01/?page=2" | Out-Null
    } catch {
        $legacyStatus = $_.Exception.Response.StatusCode.value__
        $legacyLocation = "$($_.Exception.Response.Headers.Location)"
    }
    Assert-True ($legacyStatus -eq 301) "旧形态 /2027/01/?page=2 返回 301"
    Assert-True ($legacyLocation -eq "/2027/01/page/2/") "301 指向 /2027/01/page/2/（实际 $legacyLocation）"

    # ---------- 3b. 首页分页形态：/page/N/ + rel=next/prev ----------
    $home1 = Get-Page "/"
    Assert-True ($home1.Content.Contains('rel="next" href="/page/2/"')) "首页分页链接为 /page/2/ 并带 rel=next"
    $home2 = Get-Page "/page/2/"
    Assert-True ($home2.StatusCode -eq 200) "首页第 2 页（路径形态）返回 200"
    Assert-True ($home2.Content.Contains('rel="prev" href="/"')) "首页第 2 页的上一页指向 /"
    $legacyHome = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/?page=2" | Out-Null
    } catch {
        $legacyHome = "$($_.Exception.Response.Headers.Location)"
    }
    Assert-True ($legacyHome -eq "/page/2/") "首页旧形态 /?page=2 301 到 /page/2/（实际 $legacyHome）"

    # 越界页：WP `handle_404()` 对一个文章都没命中的分页请求返回 404（首屏空结果才留 200）。
    $overflowStatus = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/page/9/" | Out-Null
    } catch {
        $overflowStatus = $_.Exception.Response.StatusCode.value__
    }
    Assert-True ($overflowStatus -eq 404) "首页越界页 /page/9/ 返回 404（实际 $overflowStatus）"
    $monthOverflow = $null
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -MaximumRedirection 0 "$BaseUrl/2027/01/page/9/" | Out-Null
    } catch {
        $monthOverflow = $_.Exception.Response.StatusCode.value__
    }
    Assert-True ($monthOverflow -eq 404) "月归档越界页 /2027/01/page/9/ 返回 404（实际 $monthOverflow）"

    # ---------- 3c. 日归档分页：/YYYY/MM/DD/page/N/（5 段路径） ----------
    $thirdId = Insert-SamplePost "$MarkerSlug-third" "日期归档样本 2027-01-02 补" "2027-01-02 18:00:00"
    Assert-True (-not [string]::IsNullOrWhiteSpace($thirdId)) "插入当日第二条样本（ID=$thirdId）"
    $day1 = Get-Page "/2027/01/02/"
    Assert-True ($day1.Content.Contains('rel="next" href="/2027/01/02/page/2/"')) "日归档分页链接为 /2027/01/02/page/2/"
    $day2 = Get-Page "/2027/01/02/page/2/"
    Assert-True ($day2.StatusCode -eq 200) "日归档第 2 页（5 段路径）返回 200"
    Assert-True ($day2.Content.Contains("日期归档样本 2027-01-02")) "日归档第 2 页仍命中当日样本"
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='10' WHERE option_name='posts_per_page';" | Out-Null

    # ---------- 4. %tag% 生成与访问 ----------
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE slug='$MarkerTagSlug';" | Out-Null
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}terms (name, slug, term_group) VALUES ('验收归档标签', '$MarkerTagSlug', 0);" | Out-Null
    $script:newTagId = "$(Invoke-MysqlSql "SELECT term_id FROM ${TablePrefix}terms WHERE slug='$MarkerTagSlug' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}term_taxonomy (term_id, taxonomy, description, parent, count) VALUES ($script:newTagId, 'post_tag', '', 0, 0);" | Out-Null
    $script:newTagTaxonomyId = "$(Invoke-MysqlSql "SELECT term_taxonomy_id FROM ${TablePrefix}term_taxonomy WHERE term_id=$script:newTagId AND taxonomy='post_tag' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}term_relationships (object_id, term_taxonomy_id, term_order) VALUES ($newId, $script:newTagTaxonomyId, 0);" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}term_taxonomy SET count = (SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id=$script:newTagTaxonomyId) WHERE term_taxonomy_id=$script:newTagTaxonomyId;" | Out-Null

    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%tag%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $tagFront = Get-Page "/"
    Assert-True ($tagFront.Content.Contains("/$MarkerTagSlug/$MarkerSlug")) "标签型结构前台链接带标签段（/$MarkerTagSlug/$MarkerSlug）"
    $tagDetail = Get-Page "/$MarkerTagSlug/$MarkerSlug"
    Assert-True ($tagDetail.StatusCode -eq 200) "标签型固定链接可访问（200）"
    Assert-True ($tagDetail.Content.Contains("日期归档样本 2027-01-02")) "标签型链接命中文章标题"

    # ---------- 5. %post_id% 结构 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/archives/%post_id%/' WHERE option_name='permalink_structure';" | Out-Null
    $idPage = Get-Page "/archives/$newId"
    Assert-True ($idPage.StatusCode -eq 200) "含 %post_id% 的结构按 ID 命中文章（/archives/$newId）"
    Assert-True ($idPage.Content.Contains("日期归档样本 2027-01-02")) "%post_id% 链接命中文章标题"
    Assert-True ((Get-PageStatus "/archives/99999999") -eq 404) "%post_id% 结构下不存在的 ID 返回 404"
    Assert-True ((Get-PageStatus "/archives/not-a-number") -eq 404) "%post_id% 段非数字返回 404"

    # ---------- 6. 搜索计数：total 取全量匹配数 ----------
    $restoreForSearch = $originalPermalink.Replace("'", "''")
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restoreForSearch' WHERE option_name='permalink_structure';" | Out-Null
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='1' WHERE option_name='posts_per_page';" | Out-Null
    $searchPayload = Invoke-RestMethod -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts?s=%E6%97%A5%E6%9C%9F%E5%BD%92%E6%A1%A3"
    Assert-True ($searchPayload.total -ge 3) "搜索 total 为全量匹配数（实际 $($searchPayload.total)）"
    Assert-True ($searchPayload.posts.Count -eq 1) "每页 1 条时接口只返回 1 条"
    Assert-True ($searchPayload.total_pages -ge 3) "搜索 total_pages 由全量 total 推出（实际 $($searchPayload.total_pages)）"
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='10' WHERE option_name='posts_per_page';" | Out-Null
} finally {
    if ($null -ne $script:restorePermalink -and $script:restorePermalink -ne "") {
        $restore = $script:restorePermalink.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restore' WHERE option_name='permalink_structure';" | Out-Null
    }
    if ($null -ne $script:originalPerPage -and $script:originalPerPage -ne "") {
        $restorePerPage = $script:originalPerPage.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restorePerPage' WHERE option_name='posts_per_page';" | Out-Null
    }
    foreach ($id in $script:newPostIds) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$MarkerSlugOld','$MarkerSlug-second');" | Out-Null
    if ($null -ne $script:newTagTaxonomyId -and $script:newTagTaxonomyId -ne "") {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id=$script:newTagTaxonomyId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_taxonomy WHERE term_taxonomy_id=$script:newTagTaxonomyId;" | Out-Null
    }
    if ($null -ne $script:newTagId -and $script:newTagId -ne "") {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE term_id=$script:newTagId;" | Out-Null
    }
    $left = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name IN ('$MarkerSlug','$MarkerSlugOld','$MarkerSlug-second');" | Select-Object -Last 1)".Trim()
    Assert-True ($left -eq "0") "回归样本已清理"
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
