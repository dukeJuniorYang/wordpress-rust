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
    # 部分脚本（AdminUser / AuthSession / Register / ResetPassword / RoleCapability）用的是夹具账号口令变量名，
    # 与 TestPassword 同源；CI 只注入 WP_TEST_PASSWORD，这里一并映射，避免这些脚本在无 docker/.env 的 runner 上拿到空口令。
    FixturePassword = "WP_TEST_PASSWORD"
    AdminPassword   = "WP_TEST_PASSWORD"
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

# ============ 测试用 PNG 生成（跨平台，不依赖 System.Drawing / GDI+） ============
# 背景：媒体类回归脚本原先用 New-Object System.Drawing.Bitmap 画纯色图，GDI+ 只在 Windows 可用，
# Linux runner（CI 的 S2）会抛 "The type initializer for 'Windows.Win32.PInvokeGdiPlus' threw"。
# 这里用纯托管代码写 PNG：8bit RGB 纯色 + zlib 存储块（不压缩）+ CRC32，字节可预期、无外部依赖。

$script:RegressionCrc32Table = $null

function Get-RegressionCrc32 {
    param([byte[]]$Bytes, [int]$Start, [int]$Count)
    if ($null -eq $script:RegressionCrc32Table) {
        $table = New-Object 'uint32[]' 256
        for ($i = 0; $i -lt 256; $i++) {
            # 全程用 int64 运算并逐次掩码 0xFFFFFFFF，避免 PowerShell 把 -bxor 结果算成负数后无法转回 UInt32
            $c = [int64]$i
            for ($k = 0; $k -lt 8; $k++) {
                if ($c -band 1) {
                    $c = ((($c -shr 1) -bxor [int64]3988292384) -band [int64]4294967295)
                } else {
                    $c = (($c -shr 1) -band [int64]4294967295)
                }
            }
            $table[$i] = [uint32]$c
        }
        $script:RegressionCrc32Table = $table
    }
    $crc = [int64]4294967295
    for ($i = $Start; $i -lt ($Start + $Count); $i++) {
        $index = ($crc -bxor [int64]$Bytes[$i]) -band 0xFF
        $crc = ((($crc -shr 8) -bxor [int64]$script:RegressionCrc32Table[$index]) -band [int64]4294967295)
    }
    return [uint32](($crc -bxor [int64]4294967295) -band [int64]4294967295)
}

function New-TestPngBytes {
    param(
        [int]$Width = 200,
        [int]$Height = 120,
        [int]$Red = 70,
        [int]$Green = 100,
        [int]$Blue = 160
    )
    # 原始扫描行：每行 1 字节过滤类型（0=None）+ RGB 三元组
    $rowLength = 1 + $Width * 3
    $row = New-Object byte[] $rowLength
    $row[0] = 0
    for ($x = 0; $x -lt $Width; $x++) {
        $row[1 + $x * 3] = [byte]$Red
        $row[2 + $x * 3] = [byte]$Green
        $row[3 + $x * 3] = [byte]$Blue
    }
    $raw = New-Object byte[] ($rowLength * $Height)
    for ($y = 0; $y -lt $Height; $y++) {
        [Array]::Copy($row, 0, $raw, $y * $rowLength, $rowLength)
    }

    # zlib 容器：0x78 0x01 + deflate 存储块 + adler32
    $z = New-Object System.Collections.Generic.List[byte]
    $z.Add([byte]0x78)
    $z.Add([byte]0x01)
    $offset = 0
    while ($offset -lt $raw.Length) {
        $chunk = [Math]::Min(65535, $raw.Length - $offset)
        $final = 0
        if (($offset + $chunk) -ge $raw.Length) { $final = 1 }
        $nlen = (-bnot $chunk) -band 0xFFFF
        $z.Add([byte]$final)
        $z.Add([byte]($chunk -band 0xFF))
        $z.Add([byte](($chunk -shr 8) -band 0xFF))
        $z.Add([byte]($nlen -band 0xFF))
        $z.Add([byte](($nlen -shr 8) -band 0xFF))
        $slice = New-Object byte[] $chunk
        [Array]::Copy($raw, $offset, $slice, 0, $chunk)
        $z.AddRange($slice)
        $offset += $chunk
    }
    $a = 1
    $b = 0
    foreach ($value in $raw) {
        $a = ($a + $value) % 65521
        $b = ($b + $a) % 65521
    }
    $adler = ($b -shl 16) -bor $a
    $z.Add([byte](($adler -shr 24) -band 0xFF))
    $z.Add([byte](($adler -shr 16) -band 0xFF))
    $z.Add([byte](($adler -shr 8) -band 0xFF))
    $z.Add([byte]($adler -band 0xFF))

    # IHDR：宽高（大端）+ 位深 8 + 颜色类型 2（真彩）+ 压缩/过滤/隔行 0
    $ihdr = New-Object System.Collections.Generic.List[byte]
    foreach ($dim in @($Width, $Height)) {
        $ihdr.Add([byte](($dim -shr 24) -band 0xFF))
        $ihdr.Add([byte](($dim -shr 16) -band 0xFF))
        $ihdr.Add([byte](($dim -shr 8) -band 0xFF))
        $ihdr.Add([byte]($dim -band 0xFF))
    }
    $ihdr.Add([byte]8)
    $ihdr.Add([byte]2)
    $ihdr.Add([byte]0)
    $ihdr.Add([byte]0)
    $ihdr.Add([byte]0)

    $png = New-Object System.Collections.Generic.List[byte]
    $png.AddRange([byte[]]@(0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A))
    foreach ($chunk in @(
            @{ Type = 'IHDR'; Data = $ihdr.ToArray() },
            @{ Type = 'IDAT'; Data = $z.ToArray() },
            @{ Type = 'IEND'; Data = (New-Object byte[] 0) })) {
        $data = [byte[]]$chunk.Data
        $typeBytes = [System.Text.Encoding]::ASCII.GetBytes([string]$chunk.Type)
        $png.Add([byte](($data.Length -shr 24) -band 0xFF))
        $png.Add([byte](($data.Length -shr 16) -band 0xFF))
        $png.Add([byte](($data.Length -shr 8) -band 0xFF))
        $png.Add([byte]($data.Length -band 0xFF))
        $png.AddRange($typeBytes)
        $png.AddRange($data)
        $crcInput = New-Object byte[] ($typeBytes.Length + $data.Length)
        [Array]::Copy($typeBytes, 0, $crcInput, 0, $typeBytes.Length)
        [Array]::Copy($data, 0, $crcInput, $typeBytes.Length, $data.Length)
        $crc = Get-RegressionCrc32 -Bytes $crcInput -Start 0 -Count $crcInput.Length
        $png.Add([byte](($crc -shr 24) -band 0xFF))
        $png.Add([byte](($crc -shr 16) -band 0xFF))
        $png.Add([byte](($crc -shr 8) -band 0xFF))
        $png.Add([byte]($crc -band 0xFF))
    }
    return , ([byte[]]$png.ToArray())
}

function Save-TestPng {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [int]$Width = 200,
        [int]$Height = 120,
        [int]$Red = 70,
        [int]$Green = 100,
        [int]$Blue = 160
    )
    $bytes = New-TestPngBytes -Width $Width -Height $Height -Red $Red -Green $Green -Blue $Blue
    [System.IO.File]::WriteAllBytes($Path, $bytes)
    return $Path
}

# ---------------------------------------------------------------------------
# 后台 CSRF 令牌（docs/17 G-01）
#
# 后台写请求需要携带会话级 nonce（请求头 X-WP-Nonce，或表单字段 _wpnonce）。
# 各脚本统一用 Get-AdminHeaders 生成请求头：内部按 Cookie 惰性抓一次后台页面拿到
# 令牌并缓存，抓不到时降级为只带 Cookie（此时写请求会得到 403，断言会明确报错）。
# ---------------------------------------------------------------------------
$script:AdminNonceCache = @{}

function Get-AdminCsrfNonce {
    param(
        [Parameter(Mandatory = $true)][string]$BaseUrl,
        [Parameter(Mandatory = $true)][string]$Cookie
    )
    if ([string]::IsNullOrWhiteSpace($Cookie)) { return $null }
    if ($script:AdminNonceCache.ContainsKey($Cookie)) { return $script:AdminNonceCache[$Cookie] }
    $nonce = $null
    try {
        $page = Invoke-WebRequest -UseBasicParsing -TimeoutSec 10 -Headers @{ Cookie = $Cookie } "$BaseUrl/admin/posts"
        if ("$($page.Content)" -match 'var WP_NONCE="([0-9a-fA-F]+)"') { $nonce = $Matches[1] }
    } catch {
        $nonce = $null
    }
    if ($nonce) { $script:AdminNonceCache[$Cookie] = $nonce }
    return $nonce
}

function Get-AdminHeaders {
    param(
        [string]$BaseUrl,
        [string]$Cookie
    )
    if ([string]::IsNullOrWhiteSpace($Cookie)) { return @{} }
    if ([string]::IsNullOrWhiteSpace($BaseUrl)) { $BaseUrl = "http://127.0.0.1:8080" }
    $nonce = Get-AdminCsrfNonce -BaseUrl $BaseUrl -Cookie $Cookie
    if ($nonce) { return @{ Cookie = $Cookie; "X-WP-Nonce" = $nonce } }
    return @{ Cookie = $Cookie }
}

# 兼容成功响应（Headers 是字典）与异常响应（HttpResponseMessage.Headers 只有 GetValues）
# 两种形态，统一读取响应头；取不到返回 $null。
function Get-ResponseHeader {
    param(
        $Response,
        [string]$Name
    )
    if ($null -eq $Response) { return $null }
    # 成功响应的 Headers 是大小写敏感的字典，键名大小写各平台可能不同；
    # 异常响应的 HttpResponseMessage.Headers 才有 GetValues。两条路都试。
    try {
        foreach ($key in $Response.Headers.Keys) {
            if ([string]::Equals([string]$key, $Name, [System.StringComparison]::OrdinalIgnoreCase)) {
                $value = $Response.Headers[$key]
                if ($value -is [array]) { return ($value -join "; ") }
                return [string]$value
            }
        }
    } catch { }
    try {
        $values = $Response.Headers.GetValues($Name)
        if ($values) { return ($values -join "; ") }
    } catch { }
    return $null
}
