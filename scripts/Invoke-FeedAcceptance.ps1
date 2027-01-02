#!/usr/bin/env pwsh
<#
.SYNOPSIS
  真实库上的「RSS 文章订阅源」回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖 docs/17 G-15（决策 Q18：只做最小文章 RSS，评论 / 分类 feed 后置）：
    1. `/feed` 与 `/feed/` 都返回 200，`Content-Type` 为 `application/rss+xml`；
    2. 文档为 RSS 2.0，含 `<channel>` 的站点标题 / 链接 / 描述；
    3. 最近文章出现在条目中，条目链接可直接访问（200）；
    4. 标题与摘要中的 `<`、`&` 被 XML 转义；
    5. `blog_public=0` 时 feed 仍可访问（与 WP 一致），`finally` 恢复原值。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。

.EXAMPLE
  pwsh -File scripts/Invoke-FeedAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$MarkerSlug = "acceptance-feed-post",
    [string]$MarkerTitle = "Feed & <转义> 样本"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$script:originalBlogPublic = $null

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

function Get-Raw([string]$path) {
    return Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl$path"
}

try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

$escapedTitle = $MarkerTitle.Replace("'", "''")
$escapedSlug = $MarkerSlug.Replace("'", "''")
$localDate = "2027-01-02 12:00:00"

try {
    $script:originalBlogPublic = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='blog_public' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$escapedSlug';" | Out-Null
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES (1, '$localDate', '$localDate', '<p>Feed 样本正文。</p>', '$escapedTitle', '摘要 &amp; 说明', 'publish', 'open', 'closed', '$escapedSlug', '', '', '$localDate', '$localDate', '', 0, '', 0, 'post', '', 0);" | Out-Null
    $sampleId = "$(Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}posts WHERE post_name='$escapedSlug' LIMIT 1;" | Select-Object -Last 1)".Trim()
    Assert-True (-not [string]::IsNullOrWhiteSpace($sampleId)) "插入 Feed 样本（ID=$sampleId）"

    # 让样本成为 feed 首条（按 post_date 倒序，把它调到最靠前）。
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_date='2099-12-31 23:59:59', post_date_gmt='2099-12-31 23:59:59' WHERE ID=$sampleId;" | Out-Null

    # ---------- 1. 两个入口与内容类型 ----------
    $feed = Get-Raw "/feed"
    Assert-True ($feed.StatusCode -eq 200) "/feed 返回 200（实际 $($feed.StatusCode)）"
    $contentType = "$($feed.Headers['Content-Type'])"
    Assert-True ($contentType -match "application/rss\+xml") "/feed 的 Content-Type 为 application/rss+xml（实际 $contentType）"
    $feedSlash = Get-Raw "/feed/"
    Assert-True ($feedSlash.StatusCode -eq 200) "/feed/ 返回 200（实际 $($feedSlash.StatusCode)）"

    # ---------- 1.1 head 里的自动发现声明（对齐 WP feed_links()） ----------
    $homePage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/"
    $homeHtml = "$($homePage.Content)"
    Assert-True ($homeHtml -match '<link rel="alternate" type="application/rss\+xml"') "首页 head 声明 feed alternate"
    Assert-True ($homeHtml -match 'href="[^"]*/feed"') "feed alternate 指向 /feed"
    Assert-True ($homeHtml -match 'title="[^"]* &raquo; Feed"') "feed alternate 带「站点名 » Feed」标题"
    $postPage = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 "$BaseUrl/$MarkerSlug/"
    Assert-True ("$($postPage.Content)" -match '<link rel="alternate" type="application/rss\+xml"') "文章页 head 声明 feed alternate"

    # ---------- 2. 文档结构 ----------
    $xml = "$($feed.Content)"
    Assert-True ($xml.StartsWith("<?xml version=`"1.0`" encoding=`"UTF-8`"?>")) "feed 以 XML 声明开头"
    Assert-True ($xml -match '<rss version="2.0">') "feed 为 RSS 2.0"
    Assert-True ($xml -match '<channel>') "feed 含 channel 节点"
    Assert-True ($xml -match '<link>http') "channel 的站点链接为绝对地址"
    Assert-True ($xml -match '<language>zh-CN</language>') "channel 声明语言"

    # ---------- 3. 样本条目与链接可达 ----------
    Assert-True ($xml -match [regex]::Escape($MarkerSlug)) "feed 含样本文章链接"
    Assert-True ($xml -match '<item>') "feed 至少输出一个 item"
    $firstLink = ([regex]::Match($xml, '<item><title>.*?</title><link>(.*?)</link>')).Groups[1].Value
    Assert-True (-not [string]::IsNullOrWhiteSpace($firstLink)) "能取出第一条 item 链接"
    if (-not [string]::IsNullOrWhiteSpace($firstLink)) {
        # 站点 home 未配置时条目链接可能是相对路径，这里补上基地址再验证可达。
        $target = if ($firstLink -match '^https?://') { $firstLink } else { "$BaseUrl$firstLink" }
        $detail = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 $target
        Assert-True ($detail.StatusCode -eq 200) "第一条 item 链接可访问（$target）"
    }

    # ---------- 4. XML 转义 ----------
    Assert-True ($xml.Contains("Feed &amp; &lt;转义&gt; 样本")) "标题中的 & 与 <> 已转义"
    Assert-True (-not $xml.Contains("<转义>")) "feed 中不含未转义的裸标签"

    # ---------- 5. 关闭收录时 feed 仍可访问 ----------
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='0' WHERE option_name='blog_public';" | Out-Null
    $feedPrivate = Get-Raw "/feed"
    Assert-True ($feedPrivate.StatusCode -eq 200) "blog_public=0 时 /feed 仍返回 200"
    Assert-True (-not ("$($feedPrivate.Content)" -match 'noindex')) "RSS 响应不注入 robots meta"
} finally {
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name='$escapedSlug';" | Out-Null
    $left = "$(Invoke-MysqlSql "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_name='$escapedSlug';" | Select-Object -Last 1)".Trim()
    Assert-True ($left -eq "0") "Feed 样本已清理"
    if ($null -ne $script:originalBlogPublic -and $script:originalBlogPublic -ne "") {
        $restore = $script:originalBlogPublic.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$restore' WHERE option_name='blog_public';" | Out-Null
        $now = "$(Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='blog_public' LIMIT 1;" | Select-Object -Last 1)".Trim()
        Assert-True ($now -eq $script:originalBlogPublic) "blog_public 已恢复原值（$now）"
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
