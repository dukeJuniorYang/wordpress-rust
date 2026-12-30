<#
.SYNOPSIS
  真实 MySQL 库上的评论不允许关键词 / 超链接阈值规则回归脚本（#10，可复跑、自清理）。

.DESCRIPTION
  覆盖 #10（对齐 WP `comment_max_links` / `disallowed_keys`）：
    1. `comment_max_links` 阈值：含 ≥ 阈值外链锚点的评论入待审（`comment_approved='0'`），不增加文章计数；
    2. `disallowed_keys` 命中：评论标记为垃圾（`comment_approved='spam'`），不增加文章计数；
    3. 清理临时评论、回退站点选项原值与文章评论计数，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentBlacklistLinksAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$OpenSlug = "hello-wordpress-rust"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdCommentIds = @()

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

function Get-Option([string]$name) {
    $line = Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='$name';" | Select-Object -Last 1
    if ($null -eq $line) { return $null }
    return $line.Trim()
}

function Set-Option([string]$name, [string]$value) {
    $escaped = $value.Replace("'", "''")
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}options (option_name, option_value, autoload) VALUES ('$name', '$escaped', 'yes') ON DUPLICATE KEY UPDATE option_value=VALUES(option_value);" | Out-Null
}

function Restore-Option([string]$name, $original) {
    if ($null -eq $original) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}options WHERE option_name='$name';" | Out-Null
    } else {
        $escaped = $original.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$escaped' WHERE option_name='$name';" | Out-Null
    }
}

function Post-CommentForm([string]$author, [string]$content) {
    $body = "author=" + [uri]::EscapeDataString($author) + "&content=" + [uri]::EscapeDataString($content)
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/posts/$OpenSlug/comments" `
        -ContentType "application/x-www-form-urlencoded" -Body $body -MaximumRedirection 0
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
$baselineComments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments;"
$openPostId = Get-Scalar "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$OpenSlug';"
$baselineCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
$originalMaxLinks = Get-Option "comment_max_links"
$originalDisallowed = Get-Option "disallowed_keys"
Write-Host "基线：评论 $baselineComments 条，文章 $openPostId 计数 $baselineCount"

# ASCII 标记作者，避免中文经 stdin 落库编码导致按名清理失效。
$authorLinks = "reg-links-visitor"
$contentLinks = 'see <a href="https://a.test/">a</a> and <a href="https://b.test/">b</a>'
$authorSpam = "reg-blacklist-visitor"
$contentSpam = "visit casino offers now"

try {
    # 3. 超链接阈值：阈值 1，内容含 2 个锚点 → 待审，不计数
    Set-Option "comment_max_links" "1"
    Set-Option "disallowed_keys" ""
    try {
        $resp = Post-CommentForm $authorLinks $contentLinks
        Assert-True $false "超链接超阈值时评论提交应 303 跳转，实际 $($resp.StatusCode)"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $location = [string]($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1)
        $location = $location.Trim()
        $pattern = "/posts/" + $OpenSlug + "?comment=awaiting"
        Assert-True ($code -eq 303) "超链接超阈值时提交 303 跳转（实际 $code）"
        Assert-True ($location -eq $pattern) "待审回跳携带 awaiting 提示（Location=$location）"
    }
    $idLinks = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$authorLinks' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($idLinks -gt 0) "超阈值评论已落库（id=$idLinks）"
    $createdCommentIds += $idLinks
    $approvedLinks = Invoke-MysqlSql "SELECT comment_approved FROM ${TablePrefix}comments WHERE comment_ID=$idLinks;" | Select-Object -Last 1
    Assert-True ($approvedLinks.Trim() -eq "0") "超阈值评论为待审（comment_approved='0'，实际 '$($approvedLinks.Trim())'）"
    $countAfterLinks = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
    Assert-True ($countAfterLinks -eq $baselineCount) "待审评论不增加文章计数（基线 $baselineCount，当前 $countAfterLinks）"

    # 4. 不允许关键词命中：关闭链接阈值，disallowed_keys 命中 → 垃圾，不计数
    Set-Option "comment_max_links" "0"
    Set-Option "disallowed_keys" "casino"
    try {
        $resp = Post-CommentForm $authorSpam $contentSpam
        Assert-True $false "命中不允许关键词时评论提交应 303 跳转，实际 $($resp.StatusCode)"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $location = [string]($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1)
        $location = $location.Trim()
        $pattern = "/posts/" + $OpenSlug + "?comment=awaiting"
        Assert-True ($code -eq 303) "命中不允许关键词时提交 303 跳转（实际 $code）"
        Assert-True ($location -eq $pattern) "垃圾评论回跳携带 awaiting 提示（Location=$location）"
    }
    $idSpam = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$authorSpam' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($idSpam -gt 0) "垃圾评论已落库（id=$idSpam）"
    $createdCommentIds += $idSpam
    $approvedSpam = Invoke-MysqlSql "SELECT comment_approved FROM ${TablePrefix}comments WHERE comment_ID=$idSpam;" | Select-Object -Last 1
    Assert-True ($approvedSpam.Trim() -eq "spam") "命中不允许关键词评论为垃圾（comment_approved='spam'，实际 '$($approvedSpam.Trim())'）"
    $countAfterSpam = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
    Assert-True ($countAfterSpam -eq $baselineCount) "垃圾评论不增加文章计数（基线 $baselineCount，当前 $countAfterSpam）"
} finally {
    # 5. 清理：按 ID 删除临时评论（作者为 ASCII 标记，兜底按名删除）、回退站点选项与文章计数
    foreach ($id in $createdCommentIds) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$id;" | Out-Null
        }
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author IN ('$authorLinks', '$authorSpam');" | Out-Null
    Restore-Option "comment_max_links" $originalMaxLinks
    Restore-Option "disallowed_keys" $originalDisallowed
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselineCount WHERE ID=$openPostId;" | Out-Null
}

# 6. 基线回退核验
$commentsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments;"
$countRestored = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
Assert-True ($commentsAfter -eq $baselineComments) "评论数量回退基线（基线 $baselineComments，当前 $commentsAfter）"
Assert-True ($countRestored -eq $baselineCount) "文章评论计数回退基线（基线 $baselineCount，当前 $countRestored）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
