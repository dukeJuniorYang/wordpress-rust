<#
.SYNOPSIS
  真实 MySQL 库上的文章格式（G-21）回归脚本（可复跑、自清理）。

.DESCRIPTION
  按 docs/17 §1.11 的取证口径验收：文章格式按 WordPress 7.2 实现为 `post_format` 分类法术语
  （slug 固定前缀 `post-format-`），`standard`（标准）等价于「没有术语」；`set_post_format()`
  先 `sanitize_key()`，`standard` 或不在 `get_post_format_slugs()` 里的值一律落成 `''`（= 清除）。

  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退原值）；
    2. 新建带格式（aside）的已发布文章 → 库内有 `wp_terms.slug='post-format-aside'` 与
       `wp_term_taxonomy.taxonomy='post_format'`，且文章挂了 1 条关系；
    3. 后台编辑页出单选组（`name="format"`，标准项 `value="0"`，9 个 slug 齐全），且 aside 回显选中；
    4. 详情页 `<article class="post format-aside">` + 「格式：日志」；JSON 详情 `format=aside`；
    5. 列表页（首页）条目带 `format-aside`；JSON 列表项 `format=aside`；
    6. 只改标题（请求不带 format 字段）→ 库内格式关系仍在（`None` = 保留）；
    7. 选「0」（标准）→ 关系清零、详情页回到 `format-standard`、JSON `format=standard`；
    8. 改为 quote → 关系与标签跟着换（日志 → 引语）；
    9. 未知 slug（podcast）→ 按 WP 落回标准格式（关系清零）；
   10. 文章术语接口不受污染：编辑页 `term_ids` 里没有 `post_format` 术语（后台术语面板不含格式）；
   11. 清理临时文章与本次建出的格式术语，回退文章与术语计数基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-PostFormatAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-post-format"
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

function Get-Text([string]$sql) {
    return (Invoke-MysqlSql $sql | Select-Object -Last 1).Trim()
}

# 表单编码 POST：不跟随跳转，返回状态码与 Set-Cookie，便于断言 303。
function Post-Form([string]$path, [hashtable]$fields) {
    $pairs = foreach ($key in $fields.Keys) {
        "$key=" + [uri]::EscapeDataString([string]$fields[$key])
    }
    $body = ($pairs -join "&")
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0
        return @{
            Code      = [int]$response.StatusCode
            Location  = (Get-ResponseHeader $response "Location")
            SetCookie = (Get-ResponseHeader $response "Set-Cookie")
        }
    } catch {
        $resp = $_.Exception.Response
        $code = 0
        if ($resp) { $code = [int]$resp.StatusCode }
        return @{
            Code      = $code
            Location  = (Get-ResponseHeader $resp "Location")
            SetCookie = (Get-ResponseHeader $resp "Set-Cookie")
        }
    }
}

function Get-Page([string]$path, [string]$cookie) {
    $headers = @{}
    if ($cookie) { $headers["Cookie"] = $cookie }
    try {
        $response = Invoke-WebRequest -UseBasicParsing "$BaseUrl$path" -Headers $headers
        return @{ Code = [int]$response.StatusCode; Content = $response.Content }
    } catch {
        $resp = $_.Exception.Response
        $code = 0
        if ($resp) { $code = [int]$resp.StatusCode }
        return @{ Code = $code; Content = "" }
    }
}

function Get-Json([string]$path, [string]$cookie) {
    $headers = @{}
    if ($cookie) { $headers["Cookie"] = $cookie }
    return Invoke-RestMethod -UseBasicParsing -Method Get "$BaseUrl$path" -Headers $headers
}

# 当前文章的 `post_format` 关系条数。
function Get-FormatRelations([int64]$postId) {
    return Get-Scalar @"
SELECT COUNT(*) FROM ${TablePrefix}term_relationships tr
JOIN ${TablePrefix}term_taxonomy tt ON tt.term_taxonomy_id = tr.term_taxonomy_id
WHERE tr.object_id = $postId AND tt.taxonomy = 'post_format';
"@
}

# 当前文章的 `post_format` 术语 slug（无格式返回空串）。
function Get-FormatTermSlug([int64]$postId) {
    return Get-Text @"
SELECT COALESCE(MAX(t.slug), '') FROM ${TablePrefix}term_relationships tr
JOIN ${TablePrefix}term_taxonomy tt ON tt.term_taxonomy_id = tr.term_taxonomy_id
JOIN ${TablePrefix}terms t ON t.term_id = tt.term_id
WHERE tr.object_id = $postId AND tt.taxonomy = 'post_format';
"@
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 本脚本只用这两个格式术语；清理时按「无关联关系」判定可删（不依赖 count 列，
# 文章被直接删除后 count 会残留旧值）。
$usedSlugs = "'post-format-aside','post-format-quote'"

function Remove-FormatTerms {
    Invoke-MysqlSql @"
DELETE FROM ${TablePrefix}term_taxonomy
WHERE taxonomy='post_format'
  AND term_id IN (SELECT term_id FROM ${TablePrefix}terms WHERE slug IN ($usedSlugs))
  AND term_taxonomy_id NOT IN (SELECT term_taxonomy_id FROM ${TablePrefix}term_relationships);
"@ | Out-Null
    Invoke-MysqlSql @"
DELETE FROM ${TablePrefix}terms
WHERE slug IN ($usedSlugs)
  AND term_id NOT IN (SELECT term_id FROM ${TablePrefix}term_taxonomy);
"@ | Out-Null
}

# 先把上一次中断运行可能留下的空格式术语清掉，否则基线会被抬高。
Remove-FormatTerms

# 2. 基线采集
$baselinePosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$baselineTerms = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
Write-Host "基线：文章 $baselinePosts、术语 $baselineTerms"

# 3. 预置可登录哈希并记录原值
$originalHash = Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;"
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 4. 登录
    $login = Post-Form "/admin/login" @{ username = $TestLogin; password = $TestPassword }
    Assert-True ($login.Code -eq 303) "登录成功 303 跳转（实际 $($login.Code)）"
    Assert-True ($login.SetCookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
    $sessionCookie = ($login.SetCookie -split ";" | Select-Object -First 1)

    # 5. 新建带格式的文章（aside = 日志）
    $payload = @{
        title          = "格式回归临时文章"
        content        = "格式回归正文"
        excerpt        = "格式回归摘要"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
        format         = "aside"
    }
    $created = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($payload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($created.id -gt 0) "新建带格式文章返回 ID（id=$($created.id)）"
    $createdPostId = [int64]$created.id

    # 6. 库内落 `post_format` 术语与关系
    Assert-True ((Get-FormatRelations $createdPostId) -eq 1) "文章挂了 1 条 post_format 关系"
    Assert-True ((Get-FormatTermSlug $createdPostId) -eq "post-format-aside") "术语 slug 为 post-format-aside（实际 '$(Get-FormatTermSlug $createdPostId)'）"
    $termName = Get-Text "SELECT name FROM ${TablePrefix}terms WHERE slug='post-format-aside' LIMIT 1;"
    Assert-True ($termName -eq "日志") "术语名落中文标签「日志」（实际 '$termName'）"
    $taxonomyRow = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy WHERE taxonomy='post_format';"
    Assert-True ($taxonomyRow -ge 1) "wp_term_taxonomy 里有 taxonomy='post_format' 行（$taxonomyRow 条）"

    # 7. 后台编辑页：单选组齐全 + 当前格式回显
    $editor = Get-Page "/admin/posts/$createdPostId/edit" $sessionCookie
    Assert-True ($editor.Code -eq 200) "GET 编辑页返回 200（实际 $($editor.Code)）"
    Assert-True ($editor.Content -match 'name="format" value="0"') "编辑页有标准格式单选（value=0）"
    $missingSlugs = @()
    foreach ($slug in @("aside", "chat", "gallery", "link", "image", "quote", "status", "video", "audio")) {
        if (-not ($editor.Content -match "name=`"format`" value=`"$slug`"")) { $missingSlugs += $slug }
    }
    Assert-True ($missingSlugs.Count -eq 0) "编辑页列出全部 9 种格式（缺失：$($missingSlugs -join ',')）"
    Assert-True ($editor.Content -match 'value="aside" checked') "当前格式 aside 回显为选中态"
    Assert-True ($editor.Content -match "format:data.get\('format'\)") "编辑器表单经 JSON 提交 format"

    # 8. 详情页与 JSON
    $detail = Get-Json "/api/posts/$MarkerSlug" $null
    $postPath = ([uri]$detail.url).AbsolutePath
    Assert-True ($detail.format -eq "aside") "JSON 详情 format=aside（实际 '$($detail.format)'）"
    $detailPage = Get-Page $postPath $null
    Assert-True ($detailPage.Content -match '<article class="post format-aside"') "详情页 class 带 format-aside"
    Assert-True ($detailPage.Content -match "格式：日志") "详情页显示中文标签「格式：日志」"
    Assert-True (-not ($detailPage.Content -match "格式：标准")) "非标准格式不显示「标准」标签"

    # 9. 列表页与 JSON 列表
    $list = Get-Json "/api/posts" $null
    $listItem = $list.posts | Where-Object { $_.slug -eq $MarkerSlug } | Select-Object -First 1
    Assert-True ($null -ne $listItem) "JSON 列表包含临时文章"
    Assert-True ($listItem.format -eq "aside") "JSON 列表项 format=aside（实际 '$($listItem.format)'）"
    $homePage = Get-Page "/" $null
    Assert-True ($homePage.Content -match '<article class="post format-aside"') "首页列表条目带 format-aside"

    # 10. 只改标题、请求不带 format → 格式保留
    $titleOnly = @{
        title          = "格式回归临时文章（改标题）"
        content        = "格式回归正文"
        excerpt        = "格式回归摘要"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $noFormatUpdate = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
        -ContentType "application/json" -Body ($titleOnly | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($noFormatUpdate.status -eq "updated") "不带 format 的更新成功"
    Assert-True ((Get-FormatRelations $createdPostId) -eq 1) "只改标题不清格式（关系仍 1 条）"
    $keptDetail = Get-Json "/api/posts/$MarkerSlug" $null
    Assert-True ($keptDetail.format -eq "aside") "只改标题后 JSON 仍为 aside"

    # 11. 选「0」（标准）→ 清格式
    $standardPayload = $titleOnly.Clone()
    $standardPayload.format = "0"
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
        -ContentType "application/json" -Body ($standardPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    Assert-True ((Get-FormatRelations $createdPostId) -eq 0) "选「0」后格式关系清零"
    $standardDetail = Get-Json "/api/posts/$MarkerSlug" $null
    Assert-True ($standardDetail.format -eq "standard") "JSON 详情回到 format=standard"
    $standardPage = Get-Page $postPath $null
    Assert-True ($standardPage.Content -match '<article class="post format-standard"') "详情页 class 回到 format-standard"
    Assert-True (-not ($standardPage.Content -match "格式：")) "标准格式不显示格式标签"

    # 12. 改为 quote → 关系与标签跟着换
    $quotePayload = $titleOnly.Clone()
    $quotePayload.format = "quote"
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
        -ContentType "application/json" -Body ($quotePayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    Assert-True ((Get-FormatTermSlug $createdPostId) -eq "post-format-quote") "改为 quote 后术语 slug 换为 post-format-quote"
    Assert-True ((Get-FormatRelations $createdPostId) -eq 1) "换格式后关系仍只有 1 条（旧关系已清）"
    $quotePage = Get-Page $postPath $null
    Assert-True ($quotePage.Content -match "格式：引语") "详情页标签换成「格式：引语」"

    # 13. 未知 slug → 落回标准格式（对齐 set_post_format()）
    $bogusPayload = $titleOnly.Clone()
    $bogusPayload.format = "podcast"
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
        -ContentType "application/json" -Body ($bogusPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    Assert-True ((Get-FormatRelations $createdPostId) -eq 0) "未知 slug podcast 落回标准格式（关系清零）"
    $bogusDetail = Get-Json "/api/posts/$MarkerSlug" $null
    Assert-True ($bogusDetail.format -eq "standard") "未知 slug 后 JSON format=standard"

    # 14. 术语面板不受污染：编辑页不应把 post_format 术语当成可勾选术语
    $editorAgain = Get-Page "/admin/posts/$createdPostId/edit" $sessionCookie
    Assert-True (-not ($editorAgain.Content -match "post-format-aside")) "编辑页术语面板不含格式术语（不污染分类/标签）"
}
finally {
    # 15. 清理临时文章与本次建出的格式术语
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '$MarkerSlug%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '$MarkerSlug%';" | Out-Null
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Out-Null
    }
    # 只删本次用到的、已无关联的格式术语，保留其他文章正在使用的格式术语。
    Remove-FormatTerms

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 16. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
$termsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
Assert-True ($termsAfter -eq $baselineTerms) "术语数量回退基线（基线 $baselineTerms，当前 $termsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
