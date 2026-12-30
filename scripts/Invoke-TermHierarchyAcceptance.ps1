<#
.SYNOPSIS
  真实 MySQL 库上的分类层级树回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 登录拿会话 Cookie（预置可登录哈希，结束后回退占位符）；
    2. 新建父分类 P、子分类 C（parent_id=P）、标签 T（parent_id=0）；
    3. `/admin/api/terms?taxonomy=category` 中子分类 `parent_id` 指向父分类，标签 `parent_id=0`；
    4. 后台 `/admin/terms?taxonomy=category` 页面按层级输出：父分类在前、子分类缩进在其父级之下；
    5. 清理：删除子分类、父分类、标签，回退基线术语 / 分类法 / 关系计数与 user_pass 占位符。

  口径：层级树仅作用于分类（`category`）；标签（`post_tag`）保持扁平、不参与缩进；
  一期不检测循环父级、不做别名与批量编辑。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-TermHierarchyAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$TestLogin = "admin",
    [string]$TestPassword = "WpTest!2026",
    [string]$TestBcryptHash = '$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q',
    [string]$PlaceholderHash = "PLACEHOLDER_NOT_A_REAL_HASH",
    [string]$ParentSlug = "acceptance-parent-cat",
    [string]$ChildSlug = "acceptance-child-cat",
    [string]$TagSlug = "acceptance-hierarchy-tag"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$parentId = 0
$childId = 0
$tagId = 0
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
        -Headers @{ Cookie = $sessionCookie }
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
$baselineTerms = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
$baselineTax = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy;"
$baselineRel = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
Write-Host "基线：术语 $baselineTerms，分类法 $baselineTax，关系 $baselineRel"

# 3. 预置可登录哈希并记录原值
$originalHash = (Invoke-MysqlSql "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;" | Select-Object -Last 1).Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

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

try {
    # 5. 新建父分类、子分类、标签
    $parent = Post-Json "/admin/api/terms/new" @{
        name        = "层级父分类"
        slug        = $ParentSlug
        taxonomy    = "category"
        description = "层级回归父分类"
        parent_id   = 0
    }
    $parentId = [int64]$parent.id
    Assert-True ($parentId -gt 0) "新建父分类返回 ID（id=$parentId）"

    $child = Post-Json "/admin/api/terms/new" @{
        name        = "层级子分类"
        slug        = $ChildSlug
        taxonomy    = "category"
        description = "层级回归子分类"
        parent_id   = $parentId
    }
    $childId = [int64]$child.id
    Assert-True ($childId -gt 0) "新建子分类返回 ID（id=$childId）"

    $tag = Post-Json "/admin/api/terms/new" @{
        name        = "层级回归标签"
        slug        = $TagSlug
        taxonomy    = "post_tag"
        description = "层级回归标签"
        parent_id   = 0
    }
    $tagId = [int64]$tag.id
    Assert-True ($tagId -gt 0) "新建标签返回 ID（id=$tagId）"

    # 6. API 层级归属断言
    $catList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/terms?taxonomy=category" -Headers @{ Cookie = $sessionCookie }
    $childRow = $catList.terms | Where-Object { $_.id -eq $childId }
    $parentRow = $catList.terms | Where-Object { $_.id -eq $parentId }
    Assert-True ($null -ne $childRow) "子分类出现在分类 API 列表"
    Assert-True ($null -ne $parentRow) "父分类出现在分类 API 列表"
    Assert-True ([int64]$childRow.parent_id -eq $parentId) "子分类 parent_id 指向父分类（实际 $($childRow.parent_id)）"
    Assert-True ([int64]$parentRow.parent_id -eq 0) "父分类 parent_id 为 0（实际 $($parentRow.parent_id)）"

    $tagList = Invoke-RestMethod -UseBasicParsing "$BaseUrl/admin/api/terms?taxonomy=post_tag" -Headers @{ Cookie = $sessionCookie }
    $tagRow = $tagList.terms | Where-Object { $_.id -eq $tagId }
    Assert-True ($null -ne $tagRow -and [int64]$tagRow.parent_id -eq 0) "标签 parent_id 保持 0（实际 $($tagRow.parent_id)）"

    # 7. 后台分类页面层级顺序：父分类在前，子分类缩进在其父级之下
    $html = (Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/terms?taxonomy=category" -Headers @{ Cookie = $sessionCookie }).Content
    $parentIdx = $html.IndexOf($ParentSlug)
    $childIdx = $html.IndexOf($ChildSlug)
    Assert-True ($parentIdx -ge 0 -and $childIdx -ge 0) "后台分类页面包含父、子分类（父=$parentIdx，子=$childIdx）"
    Assert-True ($parentIdx -lt $childIdx) "后台分类页面父分类排在子分类之前"
    # 子分类所在行应带树形缩进前缀（└），父分类行不带该前缀。
    $childRowHtml = ($html -split "<tr>") | Where-Object { $_ -match $ChildSlug } | Select-Object -First 1
    $parentRowHtml = ($html -split "<tr>") | Where-Object { $_ -match $ParentSlug } | Select-Object -First 1
    Assert-True ($null -ne $childRowHtml -and $childRowHtml -match "└") "子分类行含树形缩进前缀（└）"
    Assert-True ($null -ne $parentRowHtml -and $parentRowHtml -notmatch "└") "父分类行不带树形缩进前缀"
}
finally {
    # 8. 清理：先子后父再标签，兜底删除残留关系与分类法行
    foreach ($tid in @($childId, $parentId, $tagId)) {
        if ($tid -gt 0) {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id IN (SELECT term_taxonomy_id FROM ${TablePrefix}term_taxonomy WHERE term_id=$tid);" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_taxonomy WHERE term_id=$tid;" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE term_id=$tid AND NOT EXISTS (SELECT 1 FROM ${TablePrefix}term_taxonomy tt WHERE tt.term_id=$tid);" | Out-Null
        }
    }
    foreach ($slug in @($ParentSlug, $ChildSlug, $TagSlug)) {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE term_taxonomy_id IN (SELECT tt.term_taxonomy_id FROM ${TablePrefix}term_taxonomy tt JOIN ${TablePrefix}terms t ON tt.term_id=t.term_id WHERE t.slug='$slug');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_taxonomy WHERE term_id IN (SELECT term_id FROM ${TablePrefix}terms WHERE slug='$slug');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}terms WHERE slug='$slug' AND NOT EXISTS (SELECT 1 FROM ${TablePrefix}term_taxonomy tt WHERE tt.term_id=${TablePrefix}terms.term_id);" | Out-Null
    }
    if ($originalHash) {
        $escapedOriginal = $originalHash.Replace("'", "''")
        Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
    }
}

# 9. 基线回退核验
$termsAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
$taxAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_taxonomy;"
$relAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}term_relationships;"
Assert-True ($termsAfter -eq $baselineTerms) "术语数量回退基线（基线 $baselineTerms，当前 $termsAfter）"
Assert-True ($taxAfter -eq $baselineTax) "分类法数量回退基线（基线 $baselineTax，当前 $taxAfter）"
Assert-True ($relAfter -eq $baselineRel) "关系数量回退基线（基线 $baselineRel，当前 $relAfter）"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
