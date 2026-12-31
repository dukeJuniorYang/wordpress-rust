<#
.SYNOPSIS
  真实库回归脚本共用的环境变量配置解析（DB 连接 / 测试向量 / 上传目录）。

.DESCRIPTION
  各 Acceptance 脚本在 param 块后 dot-source 本文件并调用 Resolve-RegressionConfig。
  配置优先级口径：
    1. 命令行显式参数（最高）
    2. 环境变量（本文件读取）
    3. 脚本硬编码默认值（最低）

  注意：PowerShell 在 param 绑定后无法回溯区分“显式传参”与“默认值”，因此本 helper
  在环境变量非空时覆盖脚本作用域变量。这意味着不要对同一参数既在命令行显式传入、
  又设置同名环境变量；CI 场景统一走环境变量注入。

  环境变量与脚本变量映射：
    WP_BASE_URL          -> BaseUrl
    DB_NAME              -> DbName
    DB_USER              -> DbUser
    DB_PASSWORD          -> DbPassword
    DB_ROOT_PASSWORD     -> DbRootPassword
    WP_TABLE_PREFIX      -> TablePrefix
    WP_UPLOAD_DIR        -> UploadDir
    WP_TEST_LOGIN        -> TestLogin
    WP_TEST_PASSWORD     -> TestPassword
    WP_TEST_BCRYPT_HASH  -> TestBcryptHash
    WP_PLACEHOLDER_HASH  -> PlaceholderHash

  另有 db_query 二进制直连连接键（不经脚本 param，由 env 直接继承给子进程）：
    DB_HOST（默认 127.0.0.1）、DB_PORT（默认 3306）、DB_ROOT_USER（默认 root）。
#>

# 临时目录兜底：Windows 上 $env:TEMP 恒有值；Linux/macOS 的 pwsh 可能只有 TMPDIR，
# 而各回归脚本用 $env:TEMP 拼临时文件路径，缺值会让 Join-Path 直接抛错。
# 这里统一回填，保证同一份脚本在本地 Windows 与 CI runner（ubuntu）都能跑。
if ([string]::IsNullOrWhiteSpace($env:TEMP)) {
    $env:TEMP = [System.IO.Path]::GetTempPath().TrimEnd([char[]]@('/', '\'))
}
if ([string]::IsNullOrWhiteSpace($env:TMP)) {
    $env:TMP = $env:TEMP
}

$RegressionEnvMap = [ordered]@{
    BaseUrl         = "WP_BASE_URL"
    DbName          = "DB_NAME"
    DbUser          = "DB_USER"
    DbPassword      = "DB_PASSWORD"
    DbRootPassword  = "DB_ROOT_PASSWORD"
    TablePrefix     = "WP_TABLE_PREFIX"
    UploadDir       = "WP_UPLOAD_DIR"
    TestLogin       = "WP_TEST_LOGIN"
    TestPassword    = "WP_TEST_PASSWORD"
    TestBcryptHash  = "WP_TEST_BCRYPT_HASH"
    PlaceholderHash = "WP_PLACEHOLDER_HASH"
}

function Resolve-RegressionConfig {
    foreach ($entry in $RegressionEnvMap.GetEnumerator()) {
        $varName = $entry.Key
        $envName = $entry.Value
        if (Test-Path "Variable:\$varName") {
            $envVal = [Environment]::GetEnvironmentVariable($envName)
            if (-not [string]::IsNullOrWhiteSpace($envVal)) {
                Set-Variable -Name $varName -Value $envVal -Scope 1
            }
        }
    }

    # 本地开发回退：env 与显式参数均为空时，从未入库的 docker/.env 读本地占位默认值。
    # 公开仓脚本不再固化明文密码；本地跑回归由 docker/.env 补齐，CI 由 secrets 注入。
    $localDevMap = [ordered]@{
        DbName         = "DB_NAME"
        DbUser         = "DB_USER"
        DbPassword     = "DB_PASSWORD"
        DbRootPassword = "DB_ROOT_PASSWORD"
        TestPassword   = "WP_TEST_PASSWORD"
        AdminPassword  = "WP_TEST_PASSWORD"
        FixturePassword = "WP_TEST_PASSWORD"
        TestBcryptHash = "WP_TEST_BCRYPT_HASH"
    }
    $localDev = Get-LocalDevEnv
    foreach ($entry in $localDevMap.GetEnumerator()) {
        $varName = $entry.Key
        $envKey = $entry.Value
        if (Test-Path "Variable:\$varName") {
            $current = Get-Variable -Name $varName -ValueOnly
            if ([string]::IsNullOrWhiteSpace($current) -and $localDev.Contains($envKey)) {
                $localVal = $localDev[$envKey]
                if (-not [string]::IsNullOrWhiteSpace($localVal)) {
                    Set-Variable -Name $varName -Value $localVal -Scope 1
                }
            }
        }
    }

    # 把连接相关脚本变量同步回进程环境变量，供 db_query 二进制子进程继承（env 缺失时回填）。
    $envSync = [ordered]@{
        DbName         = "DB_NAME"
        DbUser         = "DB_USER"
        DbPassword     = "DB_PASSWORD"
        DbRootPassword = "DB_ROOT_PASSWORD"
        TablePrefix    = "WP_TABLE_PREFIX"
    }
    foreach ($entry in $envSync.GetEnumerator()) {
        $varName = $entry.Key
        $envName = $entry.Value
        if (Test-Path "Variable:\$varName") {
            $value = Get-Variable -Name $varName -ValueOnly
            if (-not [string]::IsNullOrWhiteSpace($value) -and [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($envName))) {
                [Environment]::SetEnvironmentVariable($envName, $value)
            }
        }
    }
}

# 解析未入库的 docker/.env（KEY=VALUE，跳过注释与空行），作为本地开发占位默认值来源。
$RegressionLocalDevEnv = $null
function Get-LocalDevEnv {
    if ($null -ne $RegressionLocalDevEnv) { return $RegressionLocalDevEnv }
    $map = [ordered]@{}
    $repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
    $envFile = Join-Path $repoRoot "docker/.env"
    if (Test-Path $envFile) {
        foreach ($line in [System.IO.File]::ReadAllLines($envFile)) {
            $trimmed = $line.Trim()
            if ($trimmed -eq "" -or $trimmed.StartsWith("#")) { continue }
            $eq = $trimmed.IndexOf("=")
            if ($eq -lt 1) { continue }
            $key = $trimmed.Substring(0, $eq).Trim()
            $val = $trimmed.Substring($eq + 1).Trim()
            $map[$key] = $val
        }
    }
    $RegressionLocalDevEnv = $map
    return $map
}

# 回归编排专用 SQL 执行器（Rust 二进制，经 TCP 直连 MySQL/MariaDB，不再走 docker exec）。
$RegressionDbQueryBin = $null

function Get-DbQueryBin {
    if ($RegressionDbQueryBin) { return $RegressionDbQueryBin }
    if (-not [string]::IsNullOrWhiteSpace($env:WP_DB_QUERY_BIN)) {
        $RegressionDbQueryBin = $env:WP_DB_QUERY_BIN
        return $RegressionDbQueryBin
    }
    $binaryName = if ($IsWindows) { "db_query.exe" } else { "db_query" }
    $repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
    $RegressionDbQueryBin = Join-Path $repoRoot (Join-Path "target/debug" $binaryName)
    return $RegressionDbQueryBin
}

# 经 stdin 把一条 SQL 交给 db_query 二进制执行，返回 stdout 行（与原 docker exec mysql 口径一致）。
function Invoke-DbQuery {
    param([string]$sql)
    $bin = Get-DbQueryBin
    $sql | & $bin
}
