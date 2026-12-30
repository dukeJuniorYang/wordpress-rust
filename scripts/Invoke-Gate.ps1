<#
.SYNOPSIS
  本地门禁一键入口：格式检查 → clippy → 单元/集成测试；可选追加真实库 HTTP 回归。

.DESCRIPTION
  默认只跑不依赖真实库的本地门禁：
    1. cargo fmt --check
    2. cargo deny check licenses bans sources（许可证白名单与来源校验）
    3. cargo clippy --all-targets
    4. cargo test（单元测试 + tests/ 集成测试）
  任一步失败即记录并在最后以非零退出码结束。

  加 `-Regression` 后，再顺序执行 `scripts/Invoke-*Acceptance.ps1` 真实库回归脚本；
  这些脚本要求数据库容器在运行、服务已按真实库环境变量启动（脚本本身不编译、不起服务、
  不重建数据库，沿用既有回归口径）。回归失败会逐条汇总，不中断后续脚本。

.PARAMETER SkipFmt
  跳过 cargo fmt --check。

.PARAMETER SkipDeny
  跳过 cargo deny check licenses bans sources。

.PARAMETER SkipClippy
  跳过 cargo clippy --all-targets。

.PARAMETER SkipTest
  跳过 cargo test。

.PARAMETER Regression
  追加执行 scripts/ 下全部真实库回归脚本。

.PARAMETER BaseUrl
  回归脚本目标站点地址（透传给子脚本环境变量 WP_BASE_URL）；留空沿用各脚本默认值。

.PARAMETER DbHost
  数据库主机（DB_HOST）；留空沿用默认 127.0.0.1。

.PARAMETER DbPort
  数据库端口（DB_PORT）；留空沿用默认 3306。

.PARAMETER DbName
  数据库名（DB_NAME）；留空沿用默认。

.PARAMETER DbUser
  业务数据库账号（DB_USER）；留空沿用默认。

.PARAMETER DbPassword
  业务数据库密码（DB_PASSWORD）；留空沿用默认。

.PARAMETER DbRootUser
  root 数据库账号（DB_ROOT_USER，业务账号缺失时回退）；留空沿用默认 root。

.PARAMETER DbRootPassword
  root 数据库密码（DB_ROOT_PASSWORD，仅部分脚本使用）；留空沿用默认。

.PARAMETER TablePrefix
  表前缀（WP_TABLE_PREFIX）；留空沿用默认。

.PARAMETER UploadDir
  回归上传目录（WP_UPLOAD_DIR，仅媒体脚本使用）；留空沿用默认。

.PARAMETER TestLogin
  回归临时写入的管理员登录名（WP_TEST_LOGIN）；留空沿用各脚本默认值。

.PARAMETER TestPassword
  回归临时写入的管理员口令（WP_TEST_PASSWORD）；留空沿用各脚本默认值。

.PARAMETER TestBcryptHash
  管理员口令对应的 WordPress bcrypt 哈希（WP_TEST_BCRYPT_HASH）；留空沿用默认值。

.PARAMETER PlaceholderHash
  基线占位哈希（WP_PLACEHOLDER_HASH），脚本结束回退；留空沿用默认值。

.EXAMPLE
  pwsh -File scripts/Invoke-Gate.ps1
  pwsh -File scripts/Invoke-Gate.ps1 -Regression
  pwsh -File scripts/Invoke-Gate.ps1 -Regression -DbName ci_wp -DbUser ci -DbPassword '***'
#>

[CmdletBinding()]
param(
    [switch]$SkipFmt,
    [switch]$SkipDeny,
    [switch]$SkipClippy,
    [switch]$SkipTest,
    [switch]$Regression,
    [string]$BaseUrl = "",
    [string]$DbHost = "",
    [string]$DbPort = "",
    [string]$DbName = "",
    [string]$DbUser = "",
    [string]$DbPassword = "",
    [string]$DbRootUser = "",
    [string]$DbRootPassword = "",
    [string]$TablePrefix = "",
    [string]$UploadDir = "",
    [string]$TestLogin = "",
    [string]$TestPassword = "",
    [string]$TestBcryptHash = "",
    [string]$PlaceholderHash = ""
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root

$failures = New-Object System.Collections.Generic.List[string]

function Invoke-Step([string]$Name, [scriptblock]$Action) {
    Write-Host "`n==> $Name" -ForegroundColor Cyan
    try {
        & $Action
        if ($LASTEXITCODE -ne 0) {
            Write-Host "[FAIL] $Name 退出码 $LASTEXITCODE" -ForegroundColor Red
            $script:failures.Add("$Name（退出码 $LASTEXITCODE）")
        } else {
            Write-Host "[PASS] $Name" -ForegroundColor Green
        }
    } catch {
        Write-Host "[FAIL] $Name 异常：$($_.Exception.Message)" -ForegroundColor Red
        $script:failures.Add("$Name（异常：$($_.Exception.Message)）")
    }
}

if (-not $SkipFmt) {
    Invoke-Step "cargo fmt --check" { cargo fmt --check }
}
if (-not $SkipDeny) {
    Invoke-Step "cargo deny check licenses bans sources" { cargo deny check licenses bans sources }
}
if (-not $SkipClippy) {
    Invoke-Step "cargo clippy --all-targets" { cargo clippy --all-targets }
}
if (-not $SkipTest) {
    Invoke-Step "cargo test" { cargo test }
}

if ($Regression) {
    # 把非空连接参数注入当前进程环境变量；子脚本 dot-source RegressionCommon.ps1
    # 后按 env 覆盖脚本默认值（env 优先级：命令行显式参数 > env > 脚本默认值）。
    $envOverrides = [ordered]@{
        WP_BASE_URL          = $BaseUrl
        DB_HOST              = $DbHost
        DB_PORT              = $DbPort
        DB_NAME              = $DbName
        DB_USER              = $DbUser
        DB_PASSWORD          = $DbPassword
        DB_ROOT_USER         = $DbRootUser
        DB_ROOT_PASSWORD     = $DbRootPassword
        WP_TABLE_PREFIX      = $TablePrefix
        WP_UPLOAD_DIR        = $UploadDir
        WP_TEST_LOGIN        = $TestLogin
        WP_TEST_PASSWORD     = $TestPassword
        WP_TEST_BCRYPT_HASH  = $TestBcryptHash
        WP_PLACEHOLDER_HASH  = $PlaceholderHash
    }
    foreach ($entry in $envOverrides.GetEnumerator()) {
        if (-not [string]::IsNullOrWhiteSpace($entry.Value)) {
            [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value)
        }
    }

    # 回归脚本经 db_query 二进制 TCP 直连库；先构建该辅助 bin（target/debug），脚本经 common 解析路径。
    Invoke-Step "cargo build --bin db_query" { cargo build --bin db_query }

    $scripts = Get-ChildItem -Path $PSScriptRoot -Filter "Invoke-*Acceptance.ps1" | Sort-Object Name
    Write-Host "`n==> 真实库回归脚本 $($scripts.Count) 条" -ForegroundColor Cyan
    foreach ($script in $scripts) {
        Write-Host "`n-- $($script.Name)" -ForegroundColor Yellow
        try {
            & pwsh -File $script.FullName
            if ($LASTEXITCODE -ne 0) {
                $failures.Add("回归 $($script.Name)（退出码 $LASTEXITCODE）")
            }
        } catch {
            $failures.Add("回归 $($script.Name)（异常：$($_.Exception.Message)）")
        }
    }
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "门禁全部通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
