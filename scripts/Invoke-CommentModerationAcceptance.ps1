<#
.SYNOPSIS
  真实 MySQL 库上的评论审核规则回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 F1 切片（对齐 WP `check_comment()` 最小口径）：
    1. 开启 comment_moderation：新评论入待审（comment_approved='0'），不增加文章评论计数；
    2. 关闭全局审核、设置 moderation_keys 关键词：命中关键词的评论入待审；
    3. 回跳详情页携带 `?comment=awaiting`；
    4. 清理临时评论、回退站点选项原值与文章评论计数，基线无残留。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-CommentModerationAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "root_local_pw_2026",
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
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", "root", "-p$DbRootPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & docker @mysqlArgs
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
$originalModeration = Get-Option "comment_moderation"
$originalKeys = Get-Option "moderation_keys"
Write-Host "基线：评论 $baselineComments 条，文章 $openPostId 计数 $baselineCount"

# ASCII 标记作者，避免中文经 docker 标准输入落库编码导致按名清理失效。
$authorA = "reg-pending-visitor"
$contentA = "pending note without keyword"
$authorB = "reg-keyword-visitor"
$contentB = "buy spam now"

try {
    # 3. 开启全局审核：新评论应入待审，不增加计数
    Set-Option "comment_moderation" "1"
    Set-Option "moderation_keys" ""
    try {
        $resp = Post-CommentForm $authorA $contentA
        Assert-True $false "全局审核开启时评论提交应 303 跳转，实际 $($resp.StatusCode)"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $location = [string]($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1)
        $location = $location.Trim()
        $pattern = "/posts/" + $OpenSlug + "?comment=awaiting"
        Assert-True ($code -eq 303) "全局审核开启时提交 303 跳转（实际 $code）"
        Assert-True ($location -eq $pattern) "待审回跳携带 awaiting 提示（Location=$location）"
    }
    $idA = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$authorA' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($idA -gt 0) "评论 A 已落库（id=$idA）"
    $createdCommentIds += $idA
    $approvedA = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$idA AND comment_approved='1';"
    Assert-True ($approvedA -eq 0) "全局审核开启时评论 A 为待审（comment_approved='0'）"
    $countAfterA = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
    Assert-True ($countAfterA -eq $baselineCount) "待审评论 A 不增加文章计数（基线 $baselineCount，当前 $countAfterA）"

    # 4. 关闭全局审核、仅保留黑名单关键词：命中关键词的评论入待审
    Set-Option "comment_moderation" "0"
    Set-Option "moderation_keys" "spam"
    try {
        $resp = Post-CommentForm $authorB $contentB
        Assert-True $false "关键词命中时评论提交应 303 跳转，实际 $($resp.StatusCode)"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $location = [string]($_.Exception.Response.Headers.GetValues("Location") | Select-Object -First 1)
        $location = $location.Trim()
        $pattern = "/posts/" + $OpenSlug + "?comment=awaiting"
        Assert-True ($code -eq 303) "关键词命中时提交 303 跳转（实际 $code）"
        Assert-True ($location -eq $pattern) "待审回跳携带 awaiting 提示（Location=$location）"
    }
    $idB = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_post_ID=$openPostId AND comment_author='$authorB' ORDER BY comment_ID DESC LIMIT 1;"
    Assert-True ($idB -gt 0) "评论 B 已落库（id=$idB）"
    $createdCommentIds += $idB
    $approvedB = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$idB AND comment_approved='1';"
    Assert-True ($approvedB -eq 0) "关键词命中时评论 B 为待审（comment_approved='0'）"
    $countAfterB = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$openPostId;"
    Assert-True ($countAfterB -eq $baselineCount) "待审评论 B 不增加文章计数（基线 $baselineCount，当前 $countAfterB）"
} finally {
    # 5. 清理：按 ID 删除临时评论（作者为 ASCII 标记，兜底按名删除）、回退站点选项与文章计数
    foreach ($id in $createdCommentIds) {
        if ($id -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$id;" | Out-Null
        }
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_author IN ('$authorA', '$authorB');" | Out-Null
    Restore-Option "comment_moderation" $originalModeration
    Restore-Option "moderation_keys" $originalKeys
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
