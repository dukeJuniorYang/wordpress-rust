<#
.SYNOPSIS
  按真实库环境变量启动本地开发服务（固化既有环境变量口径，缺省回退项目基线值）。

.DESCRIPTION
  设置 DB_HOST / DB_NAME / DB_USER / DB_PASSWORD / WP_TABLE_PREFIX / BIND_ADDR /
  WP_UPLOAD_DIR 后 `cargo run` 前台启动；Ctrl+C 退出。未设置任一 DB 变量时由应用回退 SQLite。

  前置：数据库容器在运行；需要登录时先写入真实 WordPress 导出的口令哈希。
  本脚本不重建数据库、不执行回归；真实库回归见 Invoke-Gate.ps1 -Regression。

.PARAMETER DbPassword
  数据库密码；留空时从环境变量或未入库的 docker/.env 读取，不固化明文。

.EXAMPLE
  pwsh -File scripts/Start-DevServer.ps1
#>

[CmdletBinding()]
param(
    [string]$DbHost = "127.0.0.1",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "",
    [string]$TablePrefix = "wp_",
    [string]$BindAddr = "127.0.0.1:8080",
    [string]$UploadDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot "..")).Path "uploads")
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root

# 未入库 docker/.env 本地占位回退（脚本不固化明文密码）。
$localEnv = @{}
$envFile = Join-Path $root "docker/.env"
if (Test-Path $envFile) {
    foreach ($line in [System.IO.File]::ReadAllLines($envFile)) {
        $trimmed = $line.Trim()
        if ($trimmed -eq "" -or $trimmed.StartsWith("#")) { continue }
        $eq = $trimmed.IndexOf("=")
        if ($eq -lt 1) { continue }
        $localEnv[$trimmed.Substring(0, $eq).Trim()] = $trimmed.Substring($eq + 1).Trim()
    }
}
if ([string]::IsNullOrWhiteSpace($DbName) -and $localEnv.Contains("DB_NAME")) { $DbName = $localEnv["DB_NAME"] }
if ([string]::IsNullOrWhiteSpace($DbUser) -and $localEnv.Contains("DB_USER")) { $DbUser = $localEnv["DB_USER"] }
if ([string]::IsNullOrWhiteSpace($DbPassword) -and $localEnv.Contains("DB_PASSWORD")) { $DbPassword = $localEnv["DB_PASSWORD"] }

$env:DB_HOST = $DbHost
$env:DB_NAME = $DbName
$env:DB_USER = $DbUser
$env:DB_PASSWORD = $DbPassword
$env:WP_TABLE_PREFIX = $TablePrefix
$env:BIND_ADDR = $BindAddr
$env:WP_UPLOAD_DIR = $UploadDir

Write-Host "启动开发服务：$BindAddr（库 $DbName@$DbHost，前缀 $TablePrefix）" -ForegroundColor Cyan
cargo run
