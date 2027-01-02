<#
.SYNOPSIS
  真实 MySQL 库上的回收站 / 垃圾评论自动清理（G-17）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退原值）；
    2. 造数据：一篇超期回收站文章（40 天前修改）、一篇当天进回收站的文章、
       一篇已发布宿主文章、两条垃圾评论（40 天前 / 当天）；
    3. 手动触发 POST /admin/api/maintenance/sweep（自动清理节流一小时，验收需要可控入口）：
       返回 { days, posts, comments }，只删超期项；
    4. 核验：超期回收站文章被永久删除、当天回收站文章保留、已发布文章保留、
       旧垃圾评论被删除、新垃圾评论保留；
    5. 幂等：再触发一轮返回 posts=0 / comments=0；
    6. EMPTY_TRASH_DAYS=0（禁用回收站，与 WP `wp_trash_post()` 同义）场景：脚本检测到该环境变量
       为 0 时改为断言 ① sweep 返回 skipped=true 且既有 trash 数据不被自动清理，
       ② POST /admin/api/posts/{id}/trash 直接永久删除（返回 status=deleted、posts 行清除、
       不产生 trash 状态）；
    7. 清理：临时文章与评论、user_pass 回退基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-TrashSweepAcceptance.ps1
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
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$Marker = "trashsweep"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$originalHash = ""
$expiredPostId = 0
$freshPostId = 0
$hostPostId = 0
$oldSpamId = 0
$newSpamId = 0
$oldTrashId = 0
$newTrashId = 0
$trashProbeId = 0

$expiredSlug = "acceptance-$Marker-expired"
$freshSlug = "acceptance-$Marker-fresh"
$hostSlug = "acceptance-$Marker-host"
$oldSpamText = "acceptance-$Marker-old-spam"
$newSpamText = "acceptance-$Marker-new-spam"
$oldTrashText = "acceptance-$Marker-old-trash"
$newTrashText = "acceptance-$Marker-new-trash"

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

function New-TempPost([string]$slug, [string]$title) {
    $payload = @{
        title          = $title
        content        = "回收站清理验收正文 $slug"
        excerpt        = ""
        slug           = $slug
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

function Invoke-Sweep {
    Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/maintenance/sweep" `
        -Headers (@{ Accept = "application/json" } + (Get-AdminHeaders $BaseUrl $sessionCookie))
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 预置可登录哈希（记原值以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

$sweepDisabled = ($env:EMPTY_TRASH_DAYS -eq "0")

try {
    # 3. 登录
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

    # 4. 造数据
    $hostPostId = New-TempPost $hostSlug "回收站清理验收宿主文章"
    Assert-True ($hostPostId -gt 0) "宿主文章创建成功（id=$hostPostId）"

    $expiredPostId = New-TempPost $expiredSlug "回收站清理验收超期文章"
    $freshPostId = New-TempPost $freshSlug "回收站清理验收新进文章"
    Assert-True ($expiredPostId -gt 0 -and $freshPostId -gt 0) "两篇回收站样本创建成功（id=$expiredPostId / $freshPostId）"

    foreach ($id in @($expiredPostId, $freshPostId)) {
        Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_status='trash' WHERE ID=$id;" | Out-Null
    }
    # 超期样本：40 天前修改；新进样本：保持当前修改时间（刚被改成 trash 的时间）。
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_modified_gmt=DATE_SUB(UTC_TIMESTAMP(), INTERVAL 40 DAY) WHERE ID=$expiredPostId;" | Out-Null

    $expiredStatus = (Invoke-MysqlSql "SELECT post_status FROM ${TablePrefix}posts WHERE ID=$expiredPostId;" | Select-Object -Last 1).Trim()
    Assert-True ($expiredStatus -eq "trash") "超期样本处于回收站状态（$expiredStatus）"

    Invoke-MysqlSql "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, comment_date, comment_date_gmt, comment_content, comment_approved, comment_agent, comment_type, comment_parent, user_id) VALUES ($hostPostId, '超期垃圾', 'old-spam@example.test', '', '127.0.0.1', UTC_TIMESTAMP(), DATE_SUB(UTC_TIMESTAMP(), INTERVAL 40 DAY), '$oldSpamText', 'spam', 'acceptance', 'comment', 0, 0);" | Out-Null
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, comment_date, comment_date_gmt, comment_content, comment_approved, comment_agent, comment_type, comment_parent, user_id) VALUES ($hostPostId, '新垃圾', 'new-spam@example.test', '', '127.0.0.1', UTC_TIMESTAMP(), UTC_TIMESTAMP(), '$newSpamText', 'spam', 'acceptance', 'comment', 0, 0);" | Out-Null
    $oldSpamId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_content='$oldSpamText' ORDER BY comment_ID DESC LIMIT 1;"
    $newSpamId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_content='$newSpamText' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($oldSpamId -gt 0 -and $newSpamId -gt 0) "两条垃圾评论已落库（id=$oldSpamId / $newSpamId）"

    # 垃圾箱评论（D-4）：comment_approved='trash'，一条 40 天前、一条当天，与 spam 同保留期口径。
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, comment_date, comment_date_gmt, comment_content, comment_approved, comment_agent, comment_type, comment_parent, user_id) VALUES ($hostPostId, '超期垃圾箱', 'old-trash@example.test', '', '127.0.0.1', UTC_TIMESTAMP(), DATE_SUB(UTC_TIMESTAMP(), INTERVAL 40 DAY), '$oldTrashText', 'trash', 'acceptance', 'comment', 0, 0);" | Out-Null
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_IP, comment_date, comment_date_gmt, comment_content, comment_approved, comment_agent, comment_type, comment_parent, user_id) VALUES ($hostPostId, '新垃圾箱', 'new-trash@example.test', '', '127.0.0.1', UTC_TIMESTAMP(), UTC_TIMESTAMP(), '$newTrashText', 'trash', 'acceptance', 'comment', 0, 0);" | Out-Null
    $oldTrashId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_content='$oldTrashText' ORDER BY comment_ID DESC LIMIT 1;"
    $newTrashId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_content='$newTrashText' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($oldTrashId -gt 0 -and $newTrashId -gt 0) "两条垃圾箱评论已落库（id=$oldTrashId / $newTrashId）"

    # 5. 触发一轮清理
    $first = Invoke-Sweep
    Assert-True ($null -ne $first) "清理端点返回 JSON 结果"

    if ($sweepDisabled) {
        # EMPTY_TRASH_DAYS=0：回收站被禁用（对齐 WP wp_trash_post()），
        # 不会有新的回收站内容，sweep 直接 skipped；库里既有的 trash 数据不被自动清理。
        Assert-True ($first.skipped -eq $true) "EMPTY_TRASH_DAYS=0 时返回 skipped=true（实际 $($first.skipped)）"
        Assert-True ($first.posts -eq 0 -and $first.comments -eq 0) "EMPTY_TRASH_DAYS=0 时不执行删除（posts=$($first.posts), comments=$($first.comments)）"

        $trashProbeId = New-TempPost "acceptance-$Marker-trash-probe" "禁用回收站移入即删除样本"
        Assert-True ($trashProbeId -gt 0) "禁用回收站探测样本创建成功（id=$trashProbeId）"
        $trashProbe = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$trashProbeId/trash" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
        Assert-True ($trashProbe.status -eq "deleted") "EMPTY_TRASH_DAYS=0 时移入回收站直接永久删除（返回 status=$($trashProbe.status)）"
        $probeRows = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$trashProbeId;"
        Assert-True ($probeRows -eq 0) "EMPTY_TRASH_DAYS=0 时 posts 行已清除（$probeRows 行）"
        $probeTrash = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$trashProbeId AND post_status='trash';"
        Assert-True ($probeTrash -eq 0) "EMPTY_TRASH_DAYS=0 时不产生 trash 状态"

        $stillExpired = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$expiredPostId;"
        $stillOldSpam = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$oldSpamId;"
        Assert-True ($stillExpired -eq 1) "EMPTY_TRASH_DAYS=0 时库中既有回收站文章不被自动清理"
        Assert-True ($stillOldSpam -eq 1) "EMPTY_TRASH_DAYS=0 时旧垃圾评论不被自动清理"
    } else {
        Assert-True ($first.posts -ge 1) "清理至少删除 1 篇超期回收站文章（posts=$($first.posts)）"
        Assert-True ($first.comments -ge 1) "清理至少删除 1 条旧垃圾评论（comments=$($first.comments)）"
        Assert-True ($null -ne $first.days -and $first.days -gt 0) "返回的保留期 days 为正数（days=$($first.days)）"

        $expiredGone = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$expiredPostId;"
        $freshKept = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$freshPostId AND post_status='trash';"
        $hostKept = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$hostPostId AND post_status='publish';"
        $oldSpamGone = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$oldSpamId;"
        $newSpamKept = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$newSpamId;"

        Assert-True ($expiredGone -eq 0) "超期回收站文章已被永久删除"
        Assert-True ($freshKept -eq 1) "当天进回收站的文章未被误删"
        Assert-True ($hostKept -eq 1) "已发布文章未被误删"
        Assert-True ($oldSpamGone -eq 0) "超期垃圾评论已被删除"
        Assert-True ($newSpamKept -eq 1) "当天垃圾评论保留（只按保留期判定）"

        $oldTrashGone = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$oldTrashId;"
        $newTrashKept = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$newTrashId;"
        Assert-True ($oldTrashGone -eq 0) "超期垃圾箱评论已被删除（与 spam 同保留期口径）"
        Assert-True ($newTrashKept -eq 1) "当天垃圾箱评论保留"

        # 6. 幂等：再跑一轮不应再删任何东西
        $second = Invoke-Sweep
        Assert-True ($second.posts -eq 0 -and $second.comments -eq 0) "第二轮清理幂等（posts=$($second.posts), comments=$($second.comments)）"
    }
} finally {
    # 7. 清理临时数据并回退口令
    foreach ($id in @($expiredPostId, $freshPostId, $hostPostId, $trashProbeId)) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id=$id;" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$id;" | Out-Null
        }
    }
    if ($hostPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_post_ID=$hostPostId;" | Out-Null
    }
    foreach ($id in @($oldSpamId, $newSpamId, $oldTrashId, $newTrashId)) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$id;" | Out-Null
        }
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 8. 基线回退核验
$residualPosts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name IN ('$expiredSlug', '$freshSlug', '$hostSlug');"
$residualComments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_content IN ('$oldSpamText', '$newSpamText', '$oldTrashText', '$newTrashText');"
Assert-True ($residualPosts -eq 0) "临时文章无残留"
Assert-True ($residualComments -eq 0) "临时评论无残留"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
