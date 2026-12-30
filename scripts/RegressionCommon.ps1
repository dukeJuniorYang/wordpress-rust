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
    WP_CONTAINER         -> Container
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
#>

$RegressionEnvMap = [ordered]@{
    BaseUrl         = "WP_BASE_URL"
    Container       = "WP_CONTAINER"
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
}
