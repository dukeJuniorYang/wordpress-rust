<#
.SYNOPSIS
  真实 MySQL 库上的后台评论编辑与永久删除回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：后台删除 API 返回 401，编辑页 303 跳登录页；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 编辑评论：POST /admin/api/comments/{id}/edit 回写作者与内容，回读断言落库；
    4. 永久删除已审评论：新建临时已审评论，POST /admin/api/comments/{id}/delete → 200，
       文章 comment_count -1，列表与 DB 均不再出现；
    5. 不存在评论删除返回 404；
    6. 清理：finally 回退被编辑评论的作者/内容与文章计数，删除残留临时评论，回退 user_pass。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与基线回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminCommentEditDeleteAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$editCommentId = 0
$editPostId = 0
$originalAuthor = ""
$originalContent = ""
$tempCommentId = 0
$tempPostId = 0
$baselinePostCount = 0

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
        "-u", $DbUser, "-p$DbPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & docker @mysqlArgs
}

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-ScalarText([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($null -eq $line) { return "" }
    return $line.Trim()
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

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录拦截：API 返回 401，页面 303 跳登录页
try {
    Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/1/delete"
    Assert-True $false "未登录删除评论应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录删除评论 API 返回 401（实际 $code）"
}
try {
    Invoke-WebRequest -UseBasicParsing -Method Get "$BaseUrl/admin/comments/1/edit" -MaximumRedirection 0
    Assert-True $false "未登录访问编辑页应跳转登录"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303) "未登录编辑页 303 跳转登录（实际 $code）"
    Assert-True ($null -ne $location -and $location -match "/admin/login") "跳转 Location 指向登录页"
}

# 3. 定位一条既有评论作为编辑对象，记录原作者/内容以便回退
$editCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_type='comment' ORDER BY comment_ID LIMIT 1;"
Assert-True ($editCommentId -gt 0) "基线存在一条评论可供编辑（id=$editCommentId）"
if ($editCommentId -gt 0) {
    $editPostId = Get-Scalar "SELECT comment_post_ID FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
    $originalAuthor = Get-ScalarText "SELECT comment_author FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
    $originalContent = Get-ScalarText "SELECT comment_content FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
    Write-Host "编辑对象：评论 $editCommentId，文章 $editPostId"
}

# 4. 预置可登录哈希（先记录原哈希以便回退）
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录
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

    if ($editCommentId -gt 0) {
        # 6. 编辑评论：回写作者与内容
        $editBody = "author=" + [uri]::EscapeDataString("回归改后作者") + "&content=" + [uri]::EscapeDataString("回归改后内容")
        try {
            Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$editCommentId/edit" `
                -ContentType "application/x-www-form-urlencoded" -Body $editBody `
                -Headers @{ Cookie = $sessionCookie } -MaximumRedirection 0 | Out-Null
            Assert-True $false "编辑保存应跳转"
        } catch {
            $code = $_.Exception.Response.StatusCode.value__
            Assert-True ($code -eq 303) "编辑保存 303 跳转（实际 $code）"
        }

        $afterAuthor = Get-ScalarText "SELECT comment_author FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
        $afterContent = Get-ScalarText "SELECT comment_content FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
        Assert-True ($afterAuthor -eq "回归改后作者") "编辑后作者落库（实际 $afterAuthor）"
        Assert-True ($afterContent -eq "回归改后内容") "编辑后内容落库（实际 $afterContent）"

        $editPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/comments/$editCommentId/edit" -Headers @{ Cookie = $sessionCookie }
        Assert-True ($editPage.Content -match "回归改后作者") "编辑页回显改后作者"
        Assert-True ($editPage.Content -match "回归改后内容") "编辑页回显改后内容"
    }

    # 7. 新建一条临时已审评论，记录文章计数基线后永久删除
    $tempPostId = $editPostId
    $baselinePostCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$tempPostId;"
    Invoke-MysqlSql "INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_date, comment_date_gmt, comment_content, comment_approved, comment_type, comment_parent, user_id) VALUES ($tempPostId, '临时删除评论', '2026-01-01 00:00:00', '2026-01-01 00:00:00', '待永久删除', '1', 'comment', 0, 0);" | Out-Null
    $tempCommentId = Get-Scalar "SELECT comment_ID FROM ${TablePrefix}comments WHERE comment_author='临时删除评论' ORDER BY comment_ID DESC LIMIT 1;"
    Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselinePostCount + 1 WHERE ID=$tempPostId;" | Out-Null
    Assert-True ($tempCommentId -gt 0) "临时已审评论已插入（id=$tempCommentId）"

    $delete = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/$tempCommentId/delete" -Headers @{ Cookie = $sessionCookie }
    Assert-True ($delete.status -eq "deleted") "删除接口返回 status=deleted（实际 $($delete.status)）"

    $tempRow = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_ID=$tempCommentId;"
    Assert-True ($tempRow -eq 0) "删除后 DB 不再存在该评论"
    $countAfterDelete = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$tempPostId;"
    Assert-True ($countAfterDelete -eq $baselinePostCount) "删除已审评论后文章计数回退基线（基线 $baselinePostCount，当前 $countAfterDelete）"

    $allList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/comments?status=all" -Headers @{ Cookie = $sessionCookie }
    $inList = @($allList.items | Where-Object { $_.id -eq $tempCommentId })
    Assert-True ($inList.Count -eq 0) "后台列表不再出现已删除评论"

    # 8. 不存在评论删除返回 404
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/comments/999999/delete" -Headers @{ Cookie = $sessionCookie } | Out-Null
        Assert-True $false "不存在评论删除应返回 404"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 404) "不存在评论删除返回 404（实际 $code）"
    }
} finally {
    # 9. 兜底回退：被编辑评论恢复原作者/内容，删除残留临时评论，文章计数恢复基线，回退 user_pass。
    if ($editCommentId -gt 0) {
        $escapedAuthor = $originalAuthor.Replace("'", "''")
        $escapedContent = $originalContent.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}comments SET comment_author='$escapedAuthor', comment_content='$escapedContent' WHERE comment_ID=$editCommentId;" | Out-Null
    }
    if ($tempCommentId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}comments WHERE comment_ID=$tempCommentId;" | Out-Null
    }
    if ($tempPostId -gt 0) {
        Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET comment_count=$baselinePostCount WHERE ID=$tempPostId;" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 10. 基线回退核验
if ($editCommentId -gt 0) {
    $restoredAuthor = Get-ScalarText "SELECT comment_author FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
    $restoredContent = Get-ScalarText "SELECT comment_content FROM ${TablePrefix}comments WHERE comment_ID=$editCommentId;"
    Assert-True ($restoredAuthor -eq $originalAuthor) "结束后编辑评论作者回退基线"
    Assert-True ($restoredContent -eq $originalContent) "结束后编辑评论内容回退基线"
}
if ($tempPostId -gt 0) {
    $restoredCount = Get-Scalar "SELECT comment_count FROM ${TablePrefix}posts WHERE ID=$tempPostId;"
    Assert-True ($restoredCount -eq $baselinePostCount) "结束后文章计数回退基线（$baselinePostCount）"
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
