<#
.SYNOPSIS
  真实 MySQL 库上的 F9 设置细分选项读写与归一化回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 T-09-1 / T-09-2：站点邮箱、默认分类、隐私页、搜索引擎可见性、新评论默认状态、
  缩略图 / 中等 / 大尺寸等选项回读一致；非法评论状态归一化 `open`、负值尺寸归 0；结束回退基线。
    1. 登录后台读取设置基线；
    2. 写入一组新选项值，回读断言命中；
    3. 写入非法枚举与负值，回读断言归一化；
    4. finally 回退基线设置与管理员口令哈希。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-SettingsOptionsAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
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
$sessionCookie = $null
$originalHash = $null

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

function Post-Json([string]$path, $body) {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl$path" `
        -ContentType "application/json" `
        -Body ($body | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function New-Patch($baseline, [hashtable]$overrides) {
    $body = [ordered]@{
        title                       = $baseline.title
        tagline                     = $baseline.tagline
        home                        = $baseline.home
        site_url                    = $baseline.site_url
        posts_per_page              = $baseline.posts_per_page
        permalink_structure         = $baseline.permalink_structure
        category_base               = $baseline.category_base
        tag_base                    = $baseline.tag_base
        timezone_string             = $baseline.timezone_string
        gmt_offset                  = $baseline.gmt_offset
        date_format                 = $baseline.date_format
        time_format                 = $baseline.time_format
        comments_per_page           = $baseline.comments_per_page
        comment_order               = $baseline.comment_order
        thread_comments             = $baseline.thread_comments
        thread_comments_depth       = $baseline.thread_comments_depth
        show_on_front               = $baseline.show_on_front
        page_on_front               = $baseline.page_on_front
        page_for_posts              = $baseline.page_for_posts
        allowed_upload_mimes        = $baseline.allowed_upload_mimes
        comment_moderation          = $baseline.comment_moderation
        comment_previously_approved = $baseline.comment_previously_approved
        moderation_keys             = $baseline.moderation_keys
        comment_max_links            = $baseline.comment_max_links
        disallowed_keys             = $baseline.disallowed_keys
        comments_notify             = $baseline.comments_notify
        moderation_notify           = $baseline.moderation_notify
        show_avatars                = $baseline.show_avatars
        avatar_default              = $baseline.avatar_default
        admin_email                 = $baseline.admin_email
        default_category            = $baseline.default_category
        page_for_privacy_policy     = $baseline.page_for_privacy_policy
        blog_public                 = $baseline.blog_public
        default_comment_status      = $baseline.default_comment_status
        thumbnail_size_w            = $baseline.thumbnail_size_w
        thumbnail_size_h            = $baseline.thumbnail_size_h
        medium_size_w               = $baseline.medium_size_w
        medium_size_h               = $baseline.medium_size_h
        large_size_w                = $baseline.large_size_w
        large_size_h                = $baseline.large_size_h
    }
    foreach ($key in $overrides.Keys) { $body[$key] = $overrides[$key] }
    return $body
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 预置可登录哈希并登录
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }

    $baseline = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($null -ne $baseline.title) "读取设置基线成功"

    $settingsHtml = Invoke-WebRequest -UseBasicParsing -Method Get "$BaseUrl/admin/settings" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($settingsHtml.Content -match '<select name="page_for_privacy_policy">') "隐私政策页为下拉选择而非手填 ID"
    Assert-True ($settingsHtml.Content -match 'value="0"') "下拉含「未设置」选项"

    # 3. 写入新选项值并回读断言。
    $patch = New-Patch $baseline @{
        admin_email             = "site-admin@example.test"
        default_category        = 2
        page_for_privacy_policy = 3
        blog_public             = $false
        default_comment_status  = "closed"
        thumbnail_size_w        = 120
        thumbnail_size_h        = 90
        medium_size_w           = 260
        medium_size_h           = 200
        large_size_w            = 900
        large_size_h            = 700
        comment_max_links       = 2
        disallowed_keys         = "casino"
        comments_notify         = $false
        moderation_notify       = $true
        show_avatars            = $false
        avatar_default          = "identicon"
    }
    $save = Post-Json "/admin/api/settings" $patch
    Assert-True ($save.status -eq "saved") "保存新选项返回 saved（实际 $($save.status)）"

    $updated = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($updated.admin_email -eq "site-admin@example.test") "管理员邮箱回读一致（实际 $($updated.admin_email)）"
    Assert-True ($updated.default_category -eq 2) "默认分类回读一致（实际 $($updated.default_category)）"
    Assert-True ($updated.page_for_privacy_policy -eq 3) "隐私页 ID 回读一致（实际 $($updated.page_for_privacy_policy)）"
    Assert-True (-not $updated.blog_public) "搜索引擎可见性关闭已落库"
    Assert-True ($updated.default_comment_status -eq "closed") "新评论默认状态回读 closed（实际 $($updated.default_comment_status)）"
    Assert-True ($updated.thumbnail_size_w -eq 120) "缩略图宽回读一致（实际 $($updated.thumbnail_size_w)）"
    Assert-True ($updated.thumbnail_size_h -eq 90) "缩略图高回读一致（实际 $($updated.thumbnail_size_h)）"
    Assert-True ($updated.medium_size_w -eq 260) "中等尺寸宽回读一致（实际 $($updated.medium_size_w)）"
    Assert-True ($updated.medium_size_h -eq 200) "中等尺寸高回读一致（实际 $($updated.medium_size_h)）"
    Assert-True ($updated.large_size_w -eq 900) "大尺寸宽回读一致（实际 $($updated.large_size_w)）"
    Assert-True ($updated.large_size_h -eq 700) "大尺寸高回读一致（实际 $($updated.large_size_h)）"
    Assert-True ($updated.comment_max_links -eq 2) "外链阈值回读一致（实际 $($updated.comment_max_links)）"
    Assert-True ($updated.disallowed_keys -eq "casino") "不允许关键词回读一致（实际 $($updated.disallowed_keys)）"
    Assert-True (-not $updated.comments_notify) "新评论通知开关关闭已落库（实际 $($updated.comments_notify)）"
    Assert-True ($updated.moderation_notify) "待审通知开关开启已落库（实际 $($updated.moderation_notify)）"
    Assert-True (-not $updated.show_avatars) "头像展示开关关闭已落库（实际 $($updated.show_avatars)）"
    Assert-True ($updated.avatar_default -eq "identicon") "默认头像样式回读一致（实际 $($updated.avatar_default)）"

    # 4. 非法枚举与负值归一化。
    $badPatch = New-Patch $updated @{
        default_comment_status = "bogus"
        default_category       = -5
        page_for_privacy_policy = -3
        thumbnail_size_w       = -1
        thumbnail_size_h       = -2
        medium_size_w          = -3
        medium_size_h          = -4
        large_size_w           = -5
        large_size_h           = -6
        comment_max_links      = -7
        avatar_default         = "bogus-local"
    }
    Post-Json "/admin/api/settings" $badPatch | Out-Null
    $normalized = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($normalized.default_comment_status -eq "open") "非法评论状态归一化为 open（实际 $($normalized.default_comment_status)）"
    Assert-True ($normalized.default_category -eq 0) "负默认分类归 0（实际 $($normalized.default_category)）"
    Assert-True ($normalized.page_for_privacy_policy -eq 0) "负隐私页 ID 归 0（实际 $($normalized.page_for_privacy_policy)）"
    Assert-True ($normalized.thumbnail_size_w -eq 0) "负缩略图宽归 0（实际 $($normalized.thumbnail_size_w)）"
    Assert-True ($normalized.thumbnail_size_h -eq 0) "负缩略图高归 0（实际 $($normalized.thumbnail_size_h)）"
    Assert-True ($normalized.medium_size_w -eq 0) "负中等尺寸宽归 0（实际 $($normalized.medium_size_w)）"
    Assert-True ($normalized.medium_size_h -eq 0) "负中等尺寸高归 0（实际 $($normalized.medium_size_h)）"
    Assert-True ($normalized.large_size_w -eq 0) "负大尺寸宽归 0（实际 $($normalized.large_size_w)）"
    Assert-True ($normalized.large_size_h -eq 0) "负大尺寸高归 0（实际 $($normalized.large_size_h)）"
    Assert-True ($normalized.comment_max_links -eq 0) "负外链阈值归 0（实际 $($normalized.comment_max_links)）"
    Assert-True ($normalized.avatar_default -eq "mp") "非法默认头像样式归一为 mp（实际 $($normalized.avatar_default)）"
} finally {
    # 5. 回退基线设置与管理员口令哈希。
    if ($sessionCookie) {
        $restore = New-Patch $baseline @{}
        Post-Json "/admin/api/settings" $restore | Out-Null
    }
    if ($null -ne $originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 6. 基线回退核验。
$restored = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/settings" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
Assert-True ($restored.admin_email -eq $baseline.admin_email) "结束后管理员邮箱回退基线"
Assert-True ($restored.default_category -eq $baseline.default_category) "结束后默认分类回退基线"
Assert-True ($restored.page_for_privacy_policy -eq $baseline.page_for_privacy_policy) "结束后隐私页 ID 回退基线"
Assert-True ($restored.blog_public -eq $baseline.blog_public) "结束后搜索引擎可见性回退基线"
Assert-True ($restored.default_comment_status -eq $baseline.default_comment_status) "结束后评论默认状态回退基线"
Assert-True ($restored.thumbnail_size_w -eq $baseline.thumbnail_size_w) "结束后缩略图宽回退基线"
Assert-True ($restored.thumbnail_size_h -eq $baseline.thumbnail_size_h) "结束后缩略图高回退基线"
Assert-True ($restored.medium_size_w -eq $baseline.medium_size_w) "结束后中等尺寸宽回退基线"
Assert-True ($restored.medium_size_h -eq $baseline.medium_size_h) "结束后中等尺寸高回退基线"
Assert-True ($restored.large_size_w -eq $baseline.large_size_w) "结束后大尺寸宽回退基线"
Assert-True ($restored.large_size_h -eq $baseline.large_size_h) "结束后大尺寸高回退基线"
Assert-True ($restored.comment_max_links -eq $baseline.comment_max_links) "结束后外链阈值回退基线"
Assert-True ($restored.disallowed_keys -eq $baseline.disallowed_keys) "结束后不允许关键词回退基线"
Assert-True ($restored.comments_notify -eq $baseline.comments_notify) "结束后新评论通知开关回退基线"
Assert-True ($restored.moderation_notify -eq $baseline.moderation_notify) "结束后待审通知开关回退基线"
Assert-True ($restored.show_avatars -eq $baseline.show_avatars) "结束后头像展示开关回退基线"
Assert-True ($restored.avatar_default -eq $baseline.avatar_default) "结束后默认头像样式回退基线"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部设置细分选项回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
