<#
.SYNOPSIS
  按真实库环境变量启动本地开发服务（固化既有环境变量口径，缺省回退项目基线值）。

.DESCRIPTION
  设置 DB_HOST / DB_NAME / DB_USER / DB_PASSWORD / WP_TABLE_PREFIX / BIND_ADDR /
  WP_UPLOAD_DIR 后 `cargo run` 前台启动；Ctrl+C 退出。未设置任一 DB 变量时由应用回退 SQLite。

  前置：数据库容器在运行；需要登录时先写入真实 WordPress 导出的口令哈希。
  本脚本不重建数据库、不执行回归；真实库回归见 Invoke-Gate.ps1 -Regression。

.PARAMETER DbPassword
  数据库密码，默认本地基线 wp_rust_local_pw_2026。

.EXAMPLE
  pwsh -File scripts/Start-DevServer.ps1
#>

[CmdletBinding()]
param(
    [string]$DbHost = "127.0.0.1",
    [string]$DbName = "wordpress_rust",
    [string]$DbUser = "wp_rust",
    [string]$DbPassword = "wp_rust_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$BindAddr = "127.0.0.1:8080",
    [string]$UploadDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot "..")).Path "uploads")
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root

$env:DB_HOST = $DbHost
$env:DB_NAME = $DbName
$env:DB_USER = $DbUser
$env:DB_PASSWORD = $DbPassword
$env:WP_TABLE_PREFIX = $TablePrefix
$env:BIND_ADDR = $BindAddr
$env:WP_UPLOAD_DIR = $UploadDir

Write-Host "启动开发服务：$BindAddr（库 $DbName@$DbHost，前缀 $TablePrefix）" -ForegroundColor Cyan
cargo run
