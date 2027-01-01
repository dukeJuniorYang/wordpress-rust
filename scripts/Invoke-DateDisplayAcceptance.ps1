<#
.SYNOPSIS
  真实库上的「展示侧时区统一」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖展示侧时区口径（`post_date` / `post_modified` 入库 UTC，页面按站点 `gmt_offset` 渲染）：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退原值）；
    2. 插入一条 `post_date = post_modified = 2027-01-01 20:00:00`（UTC）的已发布样本；
    3. `gmt_offset = 8` 时：前台列表、详情页、后台文章列表三处都应显示次日 `2027-01-02 04:00`；
    4. 把 `gmt_offset` 临时改为 `0`：同一页面应显示 `2027-01-01 20:00`，证明渲染确实由站点偏移驱动；
    5. finally 删样本、恢复 `gmt_offset` 与 `user_pass`。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-DateDisplayAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-date-display"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$originalHash = $null
$originalOffset = $null
$catTaxonomyId = ""
$script:addedRelationship = $false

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

function Get-ResponseHeader($response, [string]$name) {
    try {
        $values = $response.Headers.GetValues($name)
        if ($values) { return ($values | Select-Object -First 1) }
    } catch {
        return $null
    }
    return $null
}

function Get-Page([string]$path) {
    return Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function Get-PageStatus([string]$path) {
    try {
        $response = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        return $response.StatusCode
    } catch {
        return $_.Exception.Response.StatusCode.value__
    }
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 记录站点偏移与可登录哈希，finally 里回退。
$originalOffset = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='gmt_offset' LIMIT 1;" | Select-Object -Last 1).Trim()
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

# 样本：UTC 2027-01-01 20:00，站点 +8 应渲染为 2027-01-02 04:00（跨日）。
$sampleUtc = "2027-01-01 20:00:00"
Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null
Invoke-MysqlSql "INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES (1, '$sampleUtc', '$sampleUtc', '<p>展示时区回归样本。</p>', '展示时区样本 2027', '', 'publish', 'open', 'closed', '$MarkerSlug', '', '', '$sampleUtc', '$sampleUtc', '', 0, '', 0, 'post', '', 0);" | Out-Null
$sampleId = (Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug' LIMIT 1;" | Select-Object -Last 1).Trim()
Assert-True (-not [string]::IsNullOrWhiteSpace($sampleId)) "插入展示时区样本（ID=$sampleId）"

try {
    # 登录
    try {
        $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    # gmt_offset = 8：三处页面都应显示本地次日 04:00
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='8' WHERE option_name='gmt_offset';" | Out-Null
    $front = Get-Page "/"
    Assert-True ($front.Content.Contains("2027-01-02 04:00")) "前台列表展示站点本地时间（2027-01-02 04:00）"
    Assert-True (-not $front.Content.Contains("2027-01-01 20:00")) "前台列表不再露出 UTC 原值"

    $detail = Get-Page "/posts/$MarkerSlug"
    Assert-True ($detail.StatusCode -eq 200) "详情页返回 200"
    Assert-True ($detail.Content.Contains("2027-01-02 04:00")) "详情页展示站点本地时间"

    $admin = Get-Page "/admin/posts"
    Assert-True ($admin.Content.Contains("2027-01-02 04:00:00")) "后台文章列表展示站点本地时间（修改时间列）"

    # 接口契约：date / modified 给站点本地时间，date_gmt / modified_gmt 给库内 UTC 原值
    $listPayload = Invoke-RestMethod -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
    $item = $listPayload.posts | Where-Object { $_.slug -eq $MarkerSlug } | Select-Object -First 1
    Assert-True ($null -ne $item) "接口 /api/posts 能查到样本"
    if ($null -ne $item) {
        Assert-True ($item.date -eq "2027-01-02 04:00:00") "接口 date 为站点本地时间（$($item.date)）"
        Assert-True ($item.date_gmt -eq "2027-01-01 20:00:00") "接口 date_gmt 为库内 UTC 原值（$($item.date_gmt)）"
    }

    $detailPayload = Invoke-RestMethod -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts/$MarkerSlug"
    Assert-True ($detailPayload.date -eq "2027-01-02 04:00:00") "详情接口 date 为站点本地时间"
    Assert-True ($detailPayload.date_gmt -eq "2027-01-01 20:00:00") "详情接口 date_gmt 为库内 UTC 原值"
    Assert-True ($detailPayload.modified -eq "2027-01-02 04:00:00") "详情接口 modified 为站点本地时间"
    Assert-True ($detailPayload.modified_gmt -eq "2027-01-01 20:00:00") "详情接口 modified_gmt 为库内 UTC 原值"

    # 日期型固定链接：/%year%/%monthnum%/%day%/%postname%/ 的日期段取站点本地日期，且该链接可访问
    $originalPermalink = (Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='permalink_structure' LIMIT 1;" | Select-Object -Last 1).Trim()
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%year%/%monthnum%/%day%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $permaFront = Get-Page "/"
    Assert-True ($permaFront.Content.Contains("/2027/1/2/$MarkerSlug")) "前台链接日期段为站点本地日期（/2027/1/2/...）"
    $permaDetail = Get-Page "/2027/1/2/$MarkerSlug"
    Assert-True ($permaDetail.StatusCode -eq 200) "日期型固定链接可访问（200）"
    Assert-True ($permaDetail.Content.Contains("2027-01-02 04:00")) "日期型链接命中的详情页仍展示本地时间"
    $permaFour = Get-Page "/2027/1/1/$MarkerSlug"
    Assert-True ($permaFour.StatusCode -eq 200) "日期段与文章不匹配时仍按 slug 命中（不做 301 校验）"
    $permaWrong = Get-Page "/2026/12/31/$MarkerSlug"
    Assert-True ($permaWrong.StatusCode -eq 200) "任意数字日期段均可命中同一 slug"
    if ($null -ne $originalPermalink -and $originalPermalink -ne "") {
        $restorePermalink = $originalPermalink.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restorePermalink' WHERE option_name='permalink_structure';" | Out-Null
    }

    # 分类型 / 作者型固定链接：%category% / %author% 的生成侧与访问侧都要通。
    # 取库中第一个分类项挂到样本上，作者段取 ID=1 的 user_nicename。
    $catTermId = "$(Invoke-MysqlSql "SELECT term_id FROM ${TablePrefix}term_taxonomy WHERE taxonomy='category' ORDER BY term_id LIMIT 1;" | Select-Object -Last 1)".Trim()
    Assert-True (-not [string]::IsNullOrWhiteSpace($catTermId)) "库中存在分类项（term_id=$catTermId）"
    $catSlug = "$(Invoke-MysqlSql "SELECT slug FROM ${TablePrefix}terms WHERE term_id=$catTermId LIMIT 1;" | Select-Object -Last 1)".Trim()
    $catTaxonomyId = "$(Invoke-MysqlSql "SELECT term_taxonomy_id FROM ${TablePrefix}term_taxonomy WHERE term_id=$catTermId LIMIT 1;" | Select-Object -Last 1)".Trim()
    $authorNicename = "$(Invoke-MysqlSql "SELECT user_nicename FROM ${TablePrefix}users WHERE ID=1 LIMIT 1;" | Select-Object -Last 1)".Trim()
    Assert-True (-not [string]::IsNullOrWhiteSpace($authorNicename)) "作者 ID=1 有 user_nicename（$authorNicename）"
    $categoryBase = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='category_base' LIMIT 1;" | Select-Object -Last 1)".Trim()
    if ([string]::IsNullOrWhiteSpace($categoryBase)) { $categoryBase = "category" }
    $relationCount = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE object_id=$sampleId AND term_taxonomy_id=$catTaxonomyId;" | Select-Object -Last 1)".Trim()
    if ([int]$relationCount -eq 0) {
        Invoke-MysqlSql "INSERT INTO ${TablePrefix}term_relationships (object_id, term_taxonomy_id, term_order) VALUES ($sampleId, $catTaxonomyId, 0);" | Out-Null
        $script:addedRelationship = $true
    }
    Invoke-MysqlSql "UPDATE ${TablePrefix}term_taxonomy SET count = (SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id=$catTaxonomyId) WHERE term_taxonomy_id=$catTaxonomyId;" | Out-Null

    # /%category%/%postname%/：链接带分类段，且两段路径命中文章
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%category%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $catFront = Get-Page "/"
    Assert-True ($catFront.Content.Contains("/$catSlug/$MarkerSlug")) "分类型结构前台链接带分类段（/$catSlug/$MarkerSlug）"
    $catDetail = Get-Page "/$catSlug/$MarkerSlug"
    Assert-True ($catDetail.StatusCode -eq 200) "分类型固定链接可访问（200）"
    Assert-True ($catDetail.Content.Contains("展示时区样本 2027")) "分类型链接命中文章标题"
    $catArchive = Get-Page "/$categoryBase/$catSlug"
    Assert-True ($catArchive.StatusCode -eq 200) "同一结构下分类归档仍可访问（/$categoryBase/$catSlug）"
    Assert-True ($catArchive.Content.Contains("展示时区样本 2027")) "分类归档页包含该分类下的样本文章"

    # /%author%/%postname%/：链接带作者 nicename 段，且两段路径命中文章
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%author%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $authorFront = Get-Page "/"
    Assert-True ($authorFront.Content.Contains("/$authorNicename/$MarkerSlug")) "作者型结构前台链接带作者段（/$authorNicename/$MarkerSlug）"
    $authorDetail = Get-Page "/$authorNicename/$MarkerSlug"
    Assert-True ($authorDetail.StatusCode -eq 200) "作者型固定链接可访问（200）"
    Assert-True ($authorDetail.Content.Contains("展示时区样本 2027")) "作者型链接命中文章标题"

    # /%year%/%monthnum%/%day%/%category%/%postname%/：五段结构走 /{a}/{b}/{c}/{d}/{e} 路由
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%year%/%monthnum%/%day%/%category%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $fiveSeg = Get-Page "/2027/1/2/$catSlug/$MarkerSlug"
    Assert-True ($fiveSeg.StatusCode -eq 200) "五段结构（年/月/日/分类/slug）可访问（200）"
    Assert-True ($fiveSeg.Content.Contains("展示时区样本 2027")) "五段结构命中文章标题"
    Assert-True ((Get-PageStatus "/2027/1/2/$catSlug/$MarkerSlug-missing") -eq 404) "五段结构下不存在的 slug 返回 404"
    if ($null -ne $originalPermalink -and $originalPermalink -ne "") {
        $restorePermalink = $originalPermalink.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restorePermalink' WHERE option_name='permalink_structure';" | Out-Null
    }

    # gmt_offset = 0：同一页面应回到 UTC 原值，证明由站点偏移驱动
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='0' WHERE option_name='gmt_offset';" | Out-Null
    $frontUtc = Get-Page "/"
    Assert-True ($frontUtc.Content.Contains("2027-01-01 20:00")) "偏移改为 0 后前台回到 UTC 原值"
    Assert-True (-not $frontUtc.Content.Contains("2027-01-02 04:00")) "偏移改为 0 后不再出现本地时间"
    $utcPayload = Invoke-RestMethod -UseBasicParsing -TimeoutSec 10 "$BaseUrl/api/posts"
    $utcItem = $utcPayload.posts | Where-Object { $_.slug -eq $MarkerSlug } | Select-Object -First 1
    Assert-True ($null -ne $utcItem -and $utcItem.date -eq "2027-01-01 20:00:00") "偏移改为 0 后接口 date 回到 UTC 原值"
    # 偏移为 0 时日期型链接的日期段也应回到 UTC 日期（2027/1/1）。
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='/%year%/%monthnum%/%day%/%postname%/' WHERE option_name='permalink_structure';" | Out-Null
    $utcFront = Get-Page "/"
    Assert-True ($utcFront.Content.Contains("/2027/1/1/$MarkerSlug")) "偏移为 0 时链接日期段回到 UTC 日期"
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restorePermalink' WHERE option_name='permalink_structure';" | Out-Null
} finally {
    # 兜底恢复固定链接结构（异常路径下前面可能没恢复）。
    if ($null -ne $originalPermalink -and $originalPermalink -ne "") {
        $restorePermalink = $originalPermalink.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restorePermalink' WHERE option_name='permalink_structure';" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null
    $remaining = Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Select-Object -Last 1
    Assert-True ([string]$remaining.Trim() -eq "0") "展示时区样本已清理"
    # 分类型断言里给样本新挂的术语关系要一并删掉，并重算该术语的 count。
    if ($script:addedRelationship -and -not [string]::IsNullOrWhiteSpace($catTaxonomyId)) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$sampleId AND term_taxonomy_id=$catTaxonomyId;" | Out-Null
        Invoke-MysqlSql "UPDATE ${TablePrefix}term_taxonomy SET count = (SELECT COUNT(*) FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id=$catTaxonomyId) WHERE term_taxonomy_id=$catTaxonomyId;" | Out-Null
        $script:addedRelationship = $false
    }
    if ($null -ne $originalOffset -and $originalOffset -ne "") {
        $restoreOffset = $originalOffset.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restoreOffset' WHERE option_name='gmt_offset';" | Out-Null
    }
    if ($null -ne $originalHash -and $originalHash -ne "") {
        $restore = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$restore' WHERE ID=1;" | Out-Null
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
