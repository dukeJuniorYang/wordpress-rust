<#
.SYNOPSIS
  真实 MySQL 库上的固定链接生成与 category_base/tag_base 归档基数覆盖回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 健康检查；默认基数下分类 / 标签前台与 API 归档路由 200，无回归；
    2. 临时改写 `category_base=topics`、`tag_base=topics-tag`，自定义基数前缀下归档路由解析到对应分类 / 标签，`base_path` 带新基数；
    3. 回退默认基数后，原 /category、/tag 路由恢复 200。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；临时改写 wp_options 后在 finally 中回退基线。

.EXAMPLE
  pwsh -File scripts/Invoke-PermalinkBaseAcceptance.ps1
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = "http://127.0.0.1:8080",
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$CategorySlug = "uncategorized",
    [string]$TagSlug = "rust",
    [string]$CustomCategoryBase = "topics",
    [string]$CustomTagBase = "topics-tag"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]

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

function Get-Option([string]$name) {
    $line = Invoke-MysqlSql "SELECT option_value FROM ${TablePrefix}options WHERE option_name='$name';" | Select-Object -Last 1
    if ($line) { return $line.Trim() }
    return ""
}

function Set-Option([string]$name, [string]$value) {
    $escaped = $value.Replace("'", "''")
    Invoke-MysqlSql "UPDATE ${TablePrefix}options SET option_value='$escaped' WHERE option_name='$name';" | Out-Null
}

function Test-Page([string]$path) {
    try {
        $r = Invoke-WebRequest -UseBasicParsing "$BaseUrl$path"
        return $r.StatusCode -eq 200
    } catch {
        return $false
    }
}

function Test-ApiBasePath([string]$path, [string]$expectedBase) {
    try {
        $payload = Invoke-RestMethod -UseBasicParsing "$BaseUrl$path"
        return [string]$payload.base_path -eq $expectedBase
    } catch {
        return $false
    }
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 记录基线基数
$originalCategoryBase = Get-Option "category_base"
$originalTagBase = Get-Option "tag_base"
Assert-True (-not [string]::IsNullOrEmpty($originalCategoryBase)) "读取基线 category_base（$originalCategoryBase）"
Assert-True (-not [string]::IsNullOrEmpty($originalTagBase)) "读取基线 tag_base（$originalTagBase）"

try {
    # 3. 默认基数路由不回归
    Assert-True (Test-Page "/category/$CategorySlug") "默认分类路由 /category/$CategorySlug 200"
    Assert-True (Test-Page "/tag/$TagSlug") "默认标签路由 /tag/$TagSlug 200"
    Assert-True (Test-ApiBasePath "/api/category/$CategorySlug" "/category/$CategorySlug") "默认分类 API base_path 一致"
    Assert-True (Test-ApiBasePath "/api/tag/$TagSlug" "/tag/$TagSlug") "默认标签 API base_path 一致"

    # 4. 临时切换自定义基数
    Set-Option "category_base" $CustomCategoryBase
    Set-Option "tag_base" $CustomTagBase
    Start-Sleep -Seconds 1

    Assert-True (Test-Page "/$CustomCategoryBase/$CategorySlug") "自定义分类路由 /$CustomCategoryBase/$CategorySlug 200"
    Assert-True (Test-Page "/$CustomTagBase/$TagSlug") "自定义标签路由 /$CustomTagBase/$TagSlug 200"
    Assert-True (Test-ApiBasePath "/api/$CustomCategoryBase/$CategorySlug" "/$CustomCategoryBase/$CategorySlug") "自定义分类 API base_path 带新基数"
    Assert-True (Test-ApiBasePath "/api/$CustomTagBase/$TagSlug" "/$CustomTagBase/$TagSlug") "自定义标签 API base_path 带新基数"
} finally {
    # 5. 回退基线基数
    Set-Option "category_base" $originalCategoryBase
    Set-Option "tag_base" $originalTagBase
    Start-Sleep -Seconds 1

    Assert-True (Test-Page "/category/$CategorySlug") "回退后默认分类路由 /category/$CategorySlug 200"
    Assert-True (Test-Page "/tag/$TagSlug") "回退后默认标签路由 /tag/$TagSlug 200"
    $revertedCategory = Get-Option "category_base"
    $revertedTag = Get-Option "tag_base"
    Assert-True ($revertedCategory -eq $originalCategoryBase) "category_base 已回退基线（$revertedCategory）"
    Assert-True ($revertedTag -eq $originalTagBase) "tag_base 已回退基线（$revertedTag）"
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
