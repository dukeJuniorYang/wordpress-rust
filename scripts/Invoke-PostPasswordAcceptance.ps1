<#
.SYNOPSIS
  真实 MySQL 库上的文章口令保护（G-20）回归脚本（可复跑、自清理）。

.DESCRIPTION
  按 docs/17 Q23「与 WordPress 保持一致」的口径验收：`wp_posts.post_password` 明文原样存、
  原样比较，后台可见 / 可改 / 可清空。前台形态对齐 `get_the_password_form()` +
  `wp-login.php?action=postpass`：口令表单投递到独立入口、通过后下发站点级口令 Cookie 并回跳文章页。

  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建带口令的已发布文章 → 库内 `post_password` 为明文原文，后台编辑页回显该口令；
    3. 未带 Cookie 时：前台详情页只给口令表单（正文不进 HTML）、JSON 详情清空正文/摘要并标 `password_required`；
    4. 列表与 feed 的摘要换成受保护占位，`password_required` 为真；
    5. 错误口令 → 303 带回 `postpass=fail` 且不下发口令 Cookie，详情页显示「密码不正确」；
    6. 正确口令 → 303 回文章页并下发 `wp_rust_postpass` Cookie（值不含明文）；
    7. 带 Cookie 后详情页与 JSON 恢复正常（正文可见、`password_required` 为假）；
    8. 清空口令后文章转公开；超长口令（256 字符）写入返回 400；
    9. 清理临时文章与术语关系，回退 posts 计数与 user_pass 基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-PostPasswordAcceptance.ps1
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
    [string]$MarkerSlug = "acceptance-post-password",
    [string]$PostSecret = "S3cret-Pass!2027"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$createdPostId = 0
$sessionCookie = $null
$postPassCookie = $null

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

# 表单编码 POST：不跟随跳转，返回状态码、Location 与 Set-Cookie，便于断言 303 / 400。
function Post-Form([string]$path, [hashtable]$fields, [string]$cookie) {
    $pairs = foreach ($key in $fields.Keys) {
        "$key=" + [uri]::EscapeDataString([string]$fields[$key])
    }
    $body = ($pairs -join "&")
    $headers = @{}
    if ($cookie) { $headers["Cookie"] = $cookie }
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -Headers $headers -MaximumRedirection 0
        return @{
            Code       = [int]$response.StatusCode
            Location   = (Get-ResponseHeader $response "Location")
            SetCookie  = (Get-ResponseHeader $response "Set-Cookie")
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

# 带 Cookie 的 GET：正文（HTML）用；失败时返回空串。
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
Write-Host "基线：文章 $baselinePosts"

# 3. 预置可登录哈希并记录原值
$originalHash = Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;"
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 4. 登录
    $login = Post-Form "/admin/login" @{ username = $TestLogin; password = $TestPassword } $null
    Assert-True ($login.Code -eq 303) "登录成功 303 跳转（实际 $($login.Code)）"
    Assert-True ($login.SetCookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
    $sessionCookie = ($login.SetCookie -split ";" | Select-Object -First 1)

    # 5. 新建带口令的已发布文章
    $createPayload = @{
        title          = "口令保护临时文章"
        content        = "口令保护正文：只有输入正确口令才能看到这段内容"
        excerpt        = "口令保护摘要：同样不应外泄"
        slug           = $MarkerSlug
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
        password       = $PostSecret
    }
    $created = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($createPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($created.id -gt 0) "新建文章返回 ID（id=$($created.id)）"
    $createdPostId = [int64]$created.id

    $storedPassword = Get-Text "SELECT post_password FROM ${TablePrefix}posts WHERE ID=$createdPostId;"
    Assert-True ($storedPassword -eq $PostSecret) "库内 post_password 为明文原文（实际 '$storedPassword'）"

    # 6. 后台编辑页回显口令
    $editor = Get-Page "/admin/posts/$createdPostId/edit" $sessionCookie
    Assert-True ($editor.Code -eq 200) "GET 编辑页返回 200（实际 $($editor.Code)）"
    Assert-True ($editor.Content -match 'name="password"') "编辑页有口令输入框"
    Assert-True ($editor.Content -match [regex]::Escape("value=`"$PostSecret`"")) "编辑页明文回显当前口令"

    # 7. 未带 Cookie：详情页只给口令表单
    $detail = Get-Json "/api/posts/$MarkerSlug" $null
    $postPath = ([uri]$detail.url).AbsolutePath
    Assert-True ($detail.password_required -eq $true) "JSON 详情标 password_required=true"
    Assert-True ([string]::IsNullOrEmpty($detail.content)) "JSON 详情正文被清空（实际 '$($detail.content)'）"
    Assert-True ([string]::IsNullOrEmpty($detail.excerpt)) "JSON 详情摘要被清空（实际 '$($detail.excerpt)'）"

    $gate = Get-Page $postPath $null
    Assert-True ($gate.Code -eq 200) "GET 详情页返回 200（实际 $($gate.Code)）"
    Assert-True ($gate.Content -match "受保护：口令保护临时文章") "详情页标题带「受保护：」前缀"
    Assert-True ($gate.Content -match 'action="/postpass"') "详情页投递到独立口令入口 /postpass"
    Assert-True ($gate.Content -match 'name="post_password"') "详情页有口令输入框"
    Assert-True ($gate.Content -match "此内容受密码保护") "详情页给出受保护提示文案"
    Assert-True (-not ($gate.Content -match "只有输入正确口令才能看到")) "详情页 HTML 不含受保护正文"
    Assert-True (-not ($gate.Content -match "同样不应外泄")) "详情页 HTML 不含受保护摘要"

    # 8. 列表与 feed 隐藏摘要
    $list = Get-Json "/api/posts" $null
    $listItem = $list.posts | Where-Object { $_.slug -eq $MarkerSlug } | Select-Object -First 1
    Assert-True ($null -ne $listItem) "列表包含临时文章"
    Assert-True ($listItem.password_required -eq $true) "列表项标 password_required=true"
    Assert-True ($listItem.excerpt -eq "没有摘要，因为这是一篇受保护的文章。") "列表摘要换成受保护占位（实际 '$($listItem.excerpt)'）"

    $feed = Get-Page "/feed" $null
    Assert-True ($feed.Content -match "没有摘要，因为这是一篇受保护的文章。") "feed 条目摘要同样是受保护占位"
    Assert-True (-not ($feed.Content -match "同样不应外泄")) "feed 不含受保护摘要原文"

    # 9. 错误口令：303 带回 postpass=fail，不下发口令 Cookie
    $wrong = Post-Form "/postpass" @{ post_id = $createdPostId; post_password = "wrong-pass"; redirect_to = $postPath } $null
    Assert-True ($wrong.Code -eq 303) "错误口令返回 303（实际 $($wrong.Code)）"
    Assert-True ($wrong.Location -eq "$postPath`?postpass=fail") "错误口令回跳带 postpass=fail（实际 $($wrong.Location)）"
    Assert-True (-not ($wrong.SetCookie -match "wp_rust_postpass=")) "错误口令不下发口令 Cookie"

    $failedPage = Get-Page "$postPath`?postpass=fail" $null
    Assert-True ($failedPage.Content -match "密码不正确") "失败回跳页显示「密码不正确」"

    # 10. 正确口令：303 回文章页并下发 Cookie
    $right = Post-Form "/postpass" @{ post_id = $createdPostId; post_password = $PostSecret; redirect_to = $postPath } $null
    Assert-True ($right.Code -eq 303) "正确口令返回 303（实际 $($right.Code)）"
    Assert-True ($right.Location -eq $postPath) "正确口令回跳文章页（实际 $($right.Location)）"
    Assert-True ($right.SetCookie -match "wp_rust_postpass=") "正确口令下发 wp_rust_postpass Cookie"
    $postPassCookie = ($right.SetCookie -split ";" | Select-Object -First 1)
    Assert-True (-not ($postPassCookie -match [regex]::Escape($PostSecret))) "口令 Cookie 值不含明文口令（实际 $postPassCookie）"

    # 11. 带 Cookie 后恢复正常
    $unlocked = Get-Page $postPath $postPassCookie
    Assert-True ($unlocked.Code -eq 200) "带 Cookie GET 详情页返回 200（实际 $($unlocked.Code)）"
    Assert-True ($unlocked.Content -match "只有输入正确口令才能看到") "带 Cookie 后正文可见"
    Assert-True (-not ($unlocked.Content -match 'action="/postpass"')) "带 Cookie 后不再显示口令表单"

    $unlockedJson = Get-Json "/api/posts/$MarkerSlug" $postPassCookie
    Assert-True ($unlockedJson.password_required -eq $false) "带 Cookie 后 JSON password_required=false"
    Assert-True ($unlockedJson.content -match "只有输入正确口令才能看到") "带 Cookie 后 JSON 正文可见"

    # 12. 另发文受保护文章：不同口令的 Cookie 不应串通
    $otherSecret = "Other-Secret-2027"
    $otherPayload = $createPayload.Clone()
    $otherPayload.slug = "$MarkerSlug-other"
    $otherPayload.title = "口令保护临时文章二号"
    $otherPayload.password = $otherSecret
    $other = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($otherPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    $otherDetail = Get-Json "/api/posts/$MarkerSlug-other" $postPassCookie
    Assert-True ($otherDetail.password_required -eq $true) "别篇文章口令不同，旧 Cookie 不能放行"
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$([int64]$other.id);" | Out-Null

    # 13. 清空口令 → 文章转公开；超长口令 400
    $clearPayload = $createPayload.Clone()
    $clearPayload.password = ""
    $update = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
        -ContentType "application/json" -Body ($clearPayload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($update.status -eq "updated") "清空口令更新成功"
    $clearedPassword = Get-Text "SELECT post_password FROM ${TablePrefix}posts WHERE ID=$createdPostId;"
    Assert-True ($clearedPassword -eq "") "库内口令已清空（实际 '$clearedPassword'）"
    $publicPage = Get-Page $postPath $null
    Assert-True ($publicPage.Content -match "只有输入正确口令才能看到") "清空口令后前台直接可读"

    $tooLong = "x" * 256
    $overlongPayload = $createPayload.Clone()
    $overlongPayload.password = $tooLong
    $overlongCode = 0
    try {
        Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$createdPostId/edit" `
            -ContentType "application/json" -Body ($overlongPayload | ConvertTo-Json -Depth 8) `
            -Headers (Get-AdminHeaders $BaseUrl $sessionCookie) | Out-Null
    } catch {
        $overlongCode = [int]$_.Exception.Response.StatusCode
    }
    Assert-True ($overlongCode -eq 400) "超长口令写入返回 400（实际 $overlongCode）"
}
finally {
    # 14. 清理临时文章
    if ($createdPostId -gt 0) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id=$createdPostId;" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE ID=$createdPostId;" | Out-Null
    }
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '$MarkerSlug%');" | Out-Null
    Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '$MarkerSlug%';" | Out-Null

    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 15. 基线回退核验
$postsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
Assert-True ($postsAfter -eq $baselinePosts) "文章数量回退基线（基线 $baselinePosts，当前 $postsAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
