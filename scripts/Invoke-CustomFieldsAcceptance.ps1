<#
.SYNOPSIS
  真实 MySQL 库上的后台自定义字段编辑（G-19）回归脚本（可复跑、自清理）。

.DESCRIPTION
  按 docs/17 Q22「与 WordPress 保持一致」的口径验收：`_` 前缀内部键不展示、不可编辑。

  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建临时文章，POST `/admin/api/posts/{id}/meta` 新增字段 → 303 回编辑页；
    3. 编辑页回显「自定义字段（1）」与新字段名 / 值，值经 HTML 转义；
    4. 覆盖同名字段只改值不增行（对齐 `update_post_meta()`）；
    5. 新增第二个字段 → 计数 2；删除一个 → 回 1，库内行同步消失；
    6. `_` 前缀键、空键、带空白键、未知 action 一律 400 且不落库；
    7. 不存在文章返回 404；编辑页不出现内部键（`_thumbnail_id`）的可编辑行；
    8. 清理临时文章与 postmeta，回退 posts / postmeta 计数与 user_pass 基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CustomFieldsAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-custom-fields"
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

function Get-MetaValue([string]$key) {
    $sql = "SELECT meta_value FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId AND meta_key='$key';"
    return (Invoke-MysqlSql $sql | Select-Object -Last 1).Trim()
}

# 表单编码 POST：不跟随跳转，返回状态码与 Location，便于断言 303 / 400 / 404。
function Post-Form([string]$path, [hashtable]$fields) {
    $pairs = foreach ($key in $fields.Keys) {
        "$key=" + [uri]::EscapeDataString([string]$fields[$key])
    }
    $body = ($pairs -join "&")
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) -MaximumRedirection 0
        return @{ Code = [int]$response.StatusCode; Location = (Get-ResponseHeader $response "Location") }
    } catch {
        $resp = $_.Exception.Response
        $code = 0
        if ($resp) { $code = [int]$resp.StatusCode }
        return @{ Code = $code; Location = (Get-ResponseHeader $resp "Location") }
    }
}

function Get-EditorPage {
    return Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/posts/$createdPostId/edit" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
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
$baselineMeta = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta;"
Write-Host "基线：文章 $baselinePosts，postmeta $baselineMeta"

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

    # 5. 新建临时文章
    $createPayload = @{
        title          = "自定义字段临时文章"
        content        = "自定义字段回归脚本生成的临时正文"
        excerpt        = ""
        slug           = $MarkerSlug
        status         = "draft"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($createPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($created.id -gt 0) "新建文章返回 ID（id=$($created.id)）"
    $createdPostId = [int64]$created.id

    # 6. 新增自定义字段
    $add = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "seo_title"; meta_value = "第一版标题" }
    Assert-True ($add.Code -eq 303) "新增自定义字段返回 303（实际 $($add.Code)）"
    Assert-True ($add.Location -eq "/admin/posts/$createdPostId/edit") "新增后回跳编辑页（实际 $($add.Location)）"
    Assert-True ((Get-MetaValue "seo_title") -eq "第一版标题") "字段值落库（实际 $(Get-MetaValue 'seo_title')）"

    # 7. 编辑页回显
    $page = Get-EditorPage
    Assert-True ($page.StatusCode -eq 200) "GET 编辑页返回 200"
    Assert-True ($page.Content -match "自定义字段（1）") "编辑页显示字段计数 1"
    Assert-True ($page.Content -match 'name="meta_key" value="seo_title"') "编辑页列出自定义字段行"
    Assert-True ($page.Content -match 'value="第一版标题"') "编辑页回显字段值"
    Assert-True ($page.Content -match "action=`"/admin/api/posts/$createdPostId/meta`"") "字段表单指向 meta 端点"
    Assert-True (-not ($page.Content -match 'value="_thumbnail_id"')) "内部键不出现在可编辑行"
    Assert-True ($page.Content -match "is_protected_meta\(\)") "编辑页说明内部键口径"

    # 8. 覆盖同名字段只改值不增行（对齐 update_post_meta）
    $update = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "update"; meta_key = "seo_title"; meta_value = "第二版标题" }
    Assert-True ($update.Code -eq 303) "覆盖字段返回 303（实际 $($update.Code)）"
    Assert-True ((Get-MetaValue "seo_title") -eq "第二版标题") "覆盖后库内为新值（实际 $(Get-MetaValue 'seo_title')）"
    $rowsForKey = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId AND meta_key='seo_title';"
    Assert-True ($rowsForKey -eq 1) "同名字段仍只有一行（实际 $rowsForKey）"
    Assert-True ((Get-EditorPage).Content -match 'value="第二版标题"') "编辑页回显覆盖后的值"

    # 9. 第二个字段与删除
    $addSecond = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "rating"; meta_value = "5" }
    Assert-True ($addSecond.Code -eq 303) "新增第二个字段返回 303（实际 $($addSecond.Code)）"
    Assert-True ((Get-EditorPage).Content -match "自定义字段（2）") "两个字段后计数为 2"
    $delete = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "delete"; meta_key = "rating"; meta_value = "" }
    Assert-True ($delete.Code -eq 303) "删除字段返回 303（实际 $($delete.Code)）"
    $rowsAfterDelete = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId AND meta_key='rating';"
    Assert-True ($rowsAfterDelete -eq 0) "删除后库内该键行消失（实际 $rowsAfterDelete）"
    Assert-True ((Get-EditorPage).Content -match "自定义字段（1）") "删除后计数回 1"

    # 10. 值经 HTML 转义（库内存原文）
    $escape = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "html_probe"; meta_value = "<b>x</b>" }
    Assert-True ($escape.Code -eq 303) "新增转义探针字段返回 303（实际 $($escape.Code)）"
    Assert-True ((Get-MetaValue "html_probe") -eq "<b>x</b>") "库内存原文（不被转义）"
    Assert-True ((Get-EditorPage).Content -match 'value="&lt;b&gt;x&lt;/b&gt;"') "编辑页输出经 HTML 转义"
    Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "delete"; meta_key = "html_probe"; meta_value = "" } | Out-Null

    # 11. 内部键 / 空键 / 带空白键 / 未知 action 一律 400 且不落库
    $protected = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "_internal_note"; meta_value = "x" }
    Assert-True ($protected.Code -eq 400) "`_` 前缀内部键返回 400（实际 $($protected.Code)）"
    $protectedRows = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId AND meta_key='_internal_note';"
    Assert-True ($protectedRows -eq 0) "内部键未落库（实际 $protectedRows）"
    $blank = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "   "; meta_value = "x" }
    Assert-True ($blank.Code -eq 400) "空字段名返回 400（实际 $($blank.Code)）"
    $space = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "add"; meta_key = "a b"; meta_value = "x" }
    Assert-True ($space.Code -eq 400) "带空白字段名返回 400（实际 $($space.Code)）"
    $bogus = Post-Form "/admin/api/posts/$createdPostId/meta" @{ action = "bogus"; meta_key = "k"; meta_value = "x" }
    Assert-True ($bogus.Code -eq 400) "未知 action 返回 400（实际 $($bogus.Code)）"
    $metaCountForPost = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId;"
    Assert-True ($metaCountForPost -eq 1) "非法请求未新增任何行（实际 $metaCountForPost）"

    # 12. 不存在文章返回 404
    $missing = Post-Form "/admin/api/posts/999999/meta" @{ action = "add"; meta_key = "k"; meta_value = "x" }
    Assert-True ($missing.Code -eq 404) "不存在文章返回 404（实际 $($missing.Code)）"
}
finally {
    # 13. 清理临时文章与 postmeta
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$MarkerSlug';" | Out-Null

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 14. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
$metaAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}postmeta;"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"
Assert-True ($metaAfter -eq $baselineMeta) "postmeta 数量回退基线（基线 $baselineMeta，当前 $metaAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
