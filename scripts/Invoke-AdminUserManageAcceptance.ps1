<#
.SYNOPSIS
  真实 MySQL 库上的后台用户分页 / 搜索 / 角色筛选 / 删除（G-11）与个人资料自助页（G-12）回归脚本（可复跑、自清理）。

.DESCRIPTION
  覆盖：
    1. 未登录拦截：用户列表 API 401，个人资料页 303 跳登录页；
    2. 登录成功：预置已知口令的 WP 原生 bcrypt 哈希，POST /admin/login 拿会话 Cookie；
    3. 分页元字段：/admin/api/users 返回 total / page / per_page / total_pages，与 SQL 基线同口径；
    4. 关键词搜索：登录名 / 邮箱 / 显示名三列 LIKE，total 与 SQL 一致；
    5. 角色筛选：capabilities LIKE '%"role"%'，total 与 SQL 一致；
    6. 组合筛选：关键词 + 角色叠加；
    7. 删除用户并转移内容：post_author 改到接收者；
    8. 删除用户并保留为无主：post_author 归 0，内容不删；
    9. 保护口径：删除当前登录账号 400；删除不存在的用户 404；
   10. 个人资料页：GET 渲染、POST 保存显示名 / 元数据、邮箱查重、当前密码校验、改密后可用新口令登录；
   11. 清理：临时用户与临时文章删除、资料原值与 user_pass 回退，用户总数回退基线。

  前置：服务已按真实库环境变量启动（默认 http://127.0.0.1:8080），MySQL 容器在运行。
  脚本不编译、不启动服务、不重建数据库；只做 HTTP 验收与临时数据清理回退。

.EXAMPLE
  pwsh -File scripts/Invoke-AdminUserManageAcceptance.ps1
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
    [string]$Marker = "batchprobe",
    [string]$MarkerSlugPrefix = "acceptance-user-batch-",
    [string]$NewPassword = "WpProfile!2027"
)

. (Join-Path $PSScriptRoot "RegressionCommon.ps1")
Resolve-RegressionConfig
$ErrorActionPreference = "Stop"
$failures = New-Object System.Collections.Generic.List[string]
$sessionCookie = $null
$createdUserIds = New-Object System.Collections.Generic.List[int64]
$createdPostIds = New-Object System.Collections.Generic.List[int64]
$originalHash = ""
$adminProfileBackup = @{}
$metaKeys = @("nickname", "first_name", "last_name", "description")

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
    (Invoke-MysqlSql $sql | Select-Object -Last 1)
}

function Get-UserList([string]$path) {
    Invoke-RestMethod -UseBasicParsing "$BaseUrl$path" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
}

function Submit-Form([string]$path, [hashtable]$fields) {
    $pairs = foreach ($entry in $fields.GetEnumerator()) {
        "$($entry.Key)=" + [uri]::EscapeDataString([string]$entry.Value)
    }
    $body = $pairs -join "&"
    $headers = Get-AdminHeaders $BaseUrl $sessionCookie
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl$path" `
            -ContentType "application/x-www-form-urlencoded" -Body $body `
            -Headers $headers -MaximumRedirection 0
        return @{ Status = [int]$response.StatusCode; Body = [string]$response.Content }
    } catch {
        # 303 跳转与 4xx 都以异常形式出现：状态码取自 Response，正文取自 ErrorDetails.Message。
        $status = 0
        $content = ""
        if ($_.Exception.Response) {
            $status = [int]$_.Exception.Response.StatusCode.value__
        }
        if ($_.ErrorDetails -and $_.ErrorDetails.Message) {
            $content = [string]$_.ErrorDetails.Message
        }
        return @{ Status = $status; Body = $content }
    }
}

function New-TempUser([string]$login, [string]$email, [string]$display, [string]$role) {
    return Submit-Form "/admin/api/users/new" @{
        user_login   = $login
        user_email   = $email
        display_name = $display
        role         = $role
        password     = $TestPassword
    }
}

function New-TempPost([string]$suffix, [int64]$authorId) {
    $payload = @{
        title          = "用户管理临时文章$suffix"
        content        = "用户删除归属转移验收正文$suffix"
        excerpt        = ""
        slug           = "$MarkerSlugPrefix$suffix"
        status         = "publish"
        post_type      = "post"
        comment_status = "open"
        terms          = @()
    }
    $created = Invoke-RestMethod -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/new" `
        -ContentType "application/json" -Body ($payload | ConvertTo-Json -Depth 8) `
        -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    $postId = [int64]$created.id
    if ($authorId -gt 0) {
        Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_author=$authorId WHERE ID=$postId;" | Out-Null
    }
    return $postId
}

# 1. 健康检查
try {
    $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 "$BaseUrl/health"
    Assert-True ($health.StatusCode -eq 200) "健康检查 /health 返回 200"
} catch {
    Assert-True $false "健康检查失败：$($_.Exception.Message)（请先启动真实库服务）"
    return
}

# 2. 未登录拦截
try {
    Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/api/users" | Out-Null
    Assert-True $false "未登录访问 /admin/api/users 应返回 401"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    Assert-True ($code -eq 401) "未登录访问用户列表 API 返回 401（实际 $code）"
}

try {
    Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/profile" -MaximumRedirection 0 | Out-Null
    Assert-True $false "未登录访问 /admin/profile 应跳转"
} catch {
    $code = $_.Exception.Response.StatusCode.value__
    $location = Get-ResponseHeader $_.Exception.Response "Location"
    Assert-True ($code -eq 303 -and $location -eq "/admin/login") "未登录访问个人资料页 303 跳 /admin/login（实际 $code -> $location）"
}

# 3. SQL 基线与上下文
$baselineUsers = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users;"
$adminId = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='admin';"
Write-Host "基线：用户 $baselineUsers，admin ID $adminId"

# 4. 预置可登录哈希并记录原值
$originalHash = (Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;").Trim()
$escapedHash = $TestBcryptHash.Replace("'", "''")
Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedHash' WHERE ID=1;" | Out-Null

try {
    # 5. 登录
    $loginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($TestPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $loginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        $cookie = Get-ResponseHeader $_.Exception.Response "Set-Cookie"
        Assert-True ($code -eq 303) "登录成功 303 跳转（实际 $code）"
        Assert-True ($null -ne $cookie -and $cookie -match "wp_rust_session=") "登录响应下发会话 Cookie"
        $sessionCookie = ($cookie -split ";" | Select-Object -First 1)
    }
    if ($null -eq $sessionCookie) {
        Assert-True $false "未取得会话 Cookie，后续用例跳过"
        return
    }

    # 6. 备份 admin 资料原值，供 finally 回退
    $adminProfileBackup.display_name = Get-Text "SELECT display_name FROM ${TablePrefix}users WHERE ID=$adminId;"
    $adminProfileBackup.user_email = Get-Text "SELECT user_email FROM ${TablePrefix}users WHERE ID=$adminId;"
    foreach ($key in $metaKeys) {
        $exists = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}usermeta WHERE user_id=$adminId AND meta_key='$key';"
        if ($exists -gt 0) {
            $adminProfileBackup["meta_$key"] = Get-Text "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$adminId AND meta_key='$key' ORDER BY umeta_id LIMIT 1;"
            $adminProfileBackup["metaExists_$key"] = $true
        } else {
            $adminProfileBackup["meta_$key"] = $null
            $adminProfileBackup["metaExists_$key"] = $false
        }
    }

    # 7. 造 3 个临时用户：2 个 author、1 个 subscriber
    $logins = @("${Marker}_u1", "${Marker}_u2", "${Marker}_u3")
    $roles = @("author", "author", "subscriber")
    for ($i = 0; $i -lt 3; $i++) {
        $result = New-TempUser $logins[$i] "$($logins[$i])@example.test" "批量用户$($i + 1)" $roles[$i]
        Assert-True ($result.Status -eq 303) "新建临时用户 $($logins[$i]) 成功 303（实际 $($result.Status)）"
        $uid = Get-Scalar "SELECT ID FROM ${TablePrefix}users WHERE user_login='$($logins[$i])';"
        Assert-True ($uid -gt 0) "临时用户 $($logins[$i]) 落库（id=$uid）"
        if ($uid -gt 0) { $createdUserIds.Add($uid) }
    }
    $u1 = $createdUserIds[0]
    $u2 = $createdUserIds[1]
    $u3 = $createdUserIds[2]
    $expectedUsers = $baselineUsers + 3

    # 8. 分页元字段与 SQL 基线一致
    $userPage1 = Get-UserList "/admin/api/users"
    Assert-True ($userPage1.total -eq $expectedUsers) "用户总数与预期一致（$($userPage1.total) / $expectedUsers）"
    Assert-True ($userPage1.per_page -eq 20) "用户每页 20 条（实际 $($userPage1.per_page)）"
    Assert-True ($userPage1.page -eq 1) "默认第一页（实际 $($userPage1.page)）"
    $expectedPages = [math]::Ceiling($expectedUsers / 20)
    Assert-True ($userPage1.total_pages -eq $expectedPages) "总页数=$expectedPages（实际 $($userPage1.total_pages)）"
    if ($expectedUsers -gt 20) {
        $userPage2 = Get-UserList "/admin/api/users?paged=2"
        Assert-True ($userPage2.page -eq 2) "第二页 page=2（实际 $($userPage2.page)）"
        $ids1 = @($userPage1.users | ForEach-Object { $_.id })
        $overlap = @($userPage2.users | Where-Object { $ids1 -contains $_.id })
        Assert-True ($overlap.Count -eq 0) "两页用户 ID 不重叠（重叠 $($overlap.Count) 条）"
    } else {
        Write-Host "[SKIP] 用户总数不足 20，跳过跨页断言" -ForegroundColor Yellow
    }

    # 9. 关键词搜索：三列 LIKE 与 SQL 同口径
    $sqlKeyword = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users WHERE user_login LIKE '%${Marker}%' OR user_email LIKE '%${Marker}%' OR display_name LIKE '%${Marker}%';"
    $searchList = Get-UserList "/admin/api/users?q=$Marker"
    Assert-True ($searchList.total -eq $sqlKeyword) "关键词搜索 total 与 SQL 一致（$($searchList.total) / $sqlKeyword）"
    Assert-True ($searchList.total -ge 3) "关键词搜索命中 3 个临时用户（实际 $($searchList.total)）"

    # 10. 角色筛选（JSON 双引号用 CHAR(34) 拼，避开各Shell的引号转义差异）
    $sqlAuthorRole = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users u JOIN ${TablePrefix}usermeta um ON um.user_id=u.ID WHERE um.meta_key='${TablePrefix}capabilities' AND um.meta_value LIKE CONCAT('%', CHAR(34), 'author', CHAR(34), '%');"
    $authorRoleList = Get-UserList "/admin/api/users?role=author"
    Assert-True ($authorRoleList.total -eq $sqlAuthorRole) "author 角色筛选 total 与 SQL 一致（$($authorRoleList.total) / $sqlAuthorRole）"
    $sqlSubRole = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users u JOIN ${TablePrefix}usermeta um ON um.user_id=u.ID WHERE um.meta_key='${TablePrefix}capabilities' AND um.meta_value LIKE CONCAT('%', CHAR(34), 'subscriber', CHAR(34), '%');"
    $subRoleList = Get-UserList "/admin/api/users?role=subscriber"
    Assert-True ($subRoleList.total -eq $sqlSubRole) "subscriber 角色筛选 total 与 SQL 一致（$($subRoleList.total) / $sqlSubRole）"

    # 11. 组合筛选
    $comboList = Get-UserList "/admin/api/users?q=$Marker&role=author"
    Assert-True ($comboList.total -eq 2) "关键词+角色组合命中 2 个 author 用户（实际 $($comboList.total)）"

    # 12. 后台用户页渲染筛选与分页控件
    $htmlPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/users?q=$Marker" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($htmlPage.StatusCode -eq 200) "带搜索的后台用户页 200"
    Assert-True ($htmlPage.Content -match ('value="' + $Marker + '"')) "用户页回显搜索关键词"
    Assert-True ($htmlPage.Content -match 'name="role"') "用户页含角色筛选下拉"
    Assert-True ($htmlPage.Content -match "共 $($searchList.total) 个用户|共 $($searchList.total) 条") "用户页展示筛选后总数"

    # 13. 删除用户并转移内容
    $postA = New-TempPost "transfer" $u1
    $createdPostIds.Add($postA)
    $deleteA = Submit-Form "/admin/api/users/$u1/delete" @{ reassign_to = "$adminId" }
    Assert-True ($deleteA.Status -eq 303) "删除用户并转移内容返回 303（实际 $($deleteA.Status)）"
    $u1Left = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users WHERE ID=$u1;"
    Assert-True ($u1Left -eq 0) "被删用户已从 users 表移除（实际 $u1Left）"
    $authorOfA = Get-Scalar "SELECT post_author FROM ${TablePrefix}posts WHERE ID=$postA;"
    Assert-True ($authorOfA -eq $adminId) "其文章归属转移到接收者（post_author=$authorOfA / $adminId）"
    $u1Meta = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}usermeta WHERE user_id=$u1;"
    Assert-True ($u1Meta -eq 0) "被删用户 usermeta 已清理（实际 $u1Meta）"

    # 14. 删除用户并保留内容为无主
    $postB = New-TempPost "orphan" $u2
    $createdPostIds.Add($postB)
    $deleteB = Submit-Form "/admin/api/users/$u2/delete" @{}
    Assert-True ($deleteB.Status -eq 303) "删除用户（不转移）返回 303（实际 $($deleteB.Status)）"
    $u2Left = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users WHERE ID=$u2;"
    Assert-True ($u2Left -eq 0) "无转移删除后用户已移除（实际 $u2Left）"
    $authorOfB = Get-Scalar "SELECT post_author FROM ${TablePrefix}posts WHERE ID=$postB;"
    Assert-True ($authorOfB -eq 0) "内容保留为无主（post_author=$authorOfB）"
    $postBLeft = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE ID=$postB;"
    Assert-True ($postBLeft -eq 1) "无主内容未被删除（实际 $postBLeft）"

    # 15. 保护口径：当前登录账号与不存在的用户
    $selfDelete = Submit-Form "/admin/api/users/$adminId/delete" @{}
    Assert-True ($selfDelete.Status -eq 400) "删除当前登录账号返回 400（实际 $($selfDelete.Status)）"
    $missingDelete = Submit-Form "/admin/api/users/999999/delete" @{}
    Assert-True ($missingDelete.Status -eq 404) "删除不存在的用户返回 404（实际 $($missingDelete.Status)）"

    # 16. 个人资料页渲染
    $profilePage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/profile" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($profilePage.StatusCode -eq 200) "个人资料页 200"
    Assert-True ($profilePage.Content -match 'name="display_name"') "资料页含显示名字段"
    Assert-True ($profilePage.Content -match 'name="user_email"') "资料页含邮箱字段"
    Assert-True ($profilePage.Content -match 'name="current_password"') "资料页含当前密码字段"
    Assert-True ($profilePage.Content -match 'name="new_password"') "资料页含新密码字段"
    Assert-True ($profilePage.Content -match $TestLogin) "资料页展示当前登录名"

    # 17. 保存资料：显示名与元数据
    $probeName = "资料探针$([DateTime]::UtcNow.ToString('HHmmss'))"
    $save = Submit-Form "/admin/profile" @{
        display_name = $probeName
        user_email   = $adminProfileBackup.user_email
        nickname     = "探针昵称"
        first_name   = "探"
        last_name    = "针"
        description  = "个人资料验收写入"
        new_password = ""
        current_password = ""
        confirm_password = ""
    }
    Assert-True ($save.Status -eq 303) "保存资料返回 303（实际 $($save.Status)）"
    $savedName = Get-Text "SELECT display_name FROM ${TablePrefix}users WHERE ID=$adminId;"
    Assert-True ($savedName -eq $probeName) "显示名已落库（$savedName）"
    $savedDesc = Get-Text "SELECT meta_value FROM ${TablePrefix}usermeta WHERE user_id=$adminId AND meta_key='description' ORDER BY umeta_id LIMIT 1;"
    Assert-True ($savedDesc -eq "个人资料验收写入") "简介已写入 usermeta（$savedDesc）"
    $savedPage = Invoke-WebRequest -UseBasicParsing "$BaseUrl/admin/profile?saved=1" -Headers (Get-AdminHeaders $BaseUrl $sessionCookie)
    Assert-True ($savedPage.Content -match "资料已保存") "保存后页面给出成功提示"
    Assert-True ($savedPage.Content -match $probeName) "保存后页面回显新显示名"

    # 18. 邮箱查重与空显示名
    $dupEmail = Submit-Form "/admin/profile" @{
        display_name = $probeName
        user_email   = "$($logins[2])@example.test"
    }
    Assert-True ($dupEmail.Status -eq 400) "占用他人邮箱返回 400（实际 $($dupEmail.Status)）"
    Assert-True ($dupEmail.Body -match "已被其他账号占用") "给出邮箱占用提示"
    $emptyName = Submit-Form "/admin/profile" @{ display_name = ""; user_email = $adminProfileBackup.user_email }
    Assert-True ($emptyName.Status -eq 400) "空显示名返回 400（实际 $($emptyName.Status)）"

    # 19. 改密：当前密码错误被拒
    $wrongPwd = Submit-Form "/admin/profile" @{
        display_name = $probeName
        user_email   = $adminProfileBackup.user_email
        new_password = $NewPassword
        confirm_password = $NewPassword
        current_password = "wrong-password-2027"
    }
    Assert-True ($wrongPwd.Status -eq 400) "当前密码错误返回 400（实际 $($wrongPwd.Status)）"
    Assert-True ($wrongPwd.Body -match "当前密码不正确") "给出当前密码不正确提示"

    # 20. 改密：正确路径 + 新口令登录
    $okPwd = Submit-Form "/admin/profile" @{
        display_name = $probeName
        user_email   = $adminProfileBackup.user_email
        new_password = $NewPassword
        confirm_password = $NewPassword
        current_password = $TestPassword
    }
    Assert-True ($okPwd.Status -eq 303) "改密成功返回 303（实际 $($okPwd.Status)）"
    $newHash = Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;"
    Assert-True ($newHash -ne $escapedHash -and $newHash.Length -gt 20) "口令哈希已更新（长度 $($newHash.Length)）"
    $newLoginBody = "username=" + [uri]::EscapeDataString($TestLogin) + "&password=" + [uri]::EscapeDataString($NewPassword)
    try {
        Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/login" `
            -ContentType "application/x-www-form-urlencoded" -Body $newLoginBody -MaximumRedirection 0 | Out-Null
        Assert-True $false "新口令登录应跳转"
    } catch {
        $code = $_.Exception.Response.StatusCode.value__
        Assert-True ($code -eq 303) "新口令可登录（303，实际 $code）"
    }
} finally {
    # 21. 清理与回退
    foreach ($id in $createdPostIds) {
        try {
            $h = Get-AdminHeaders $BaseUrl $sessionCookie
            Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$id/trash" -Body "" -Headers $h | Out-Null
            Invoke-WebRequest -UseBasicParsing -Method Post "$BaseUrl/admin/api/posts/$id/delete" -Body "" -Headers $h | Out-Null
        } catch { }
    }
    foreach ($uid in $createdUserIds) {
        try {
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$uid;" | Out-Null
            Invoke-MysqlSql "DELETE FROM ${TablePrefix}users WHERE ID=$uid;" | Out-Null
            Invoke-MysqlSql "UPDATE ${TablePrefix}posts SET post_author=0 WHERE post_author=$uid;" | Out-Null
        } catch { }
    }
    try {
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}term_relationships WHERE object_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}postmeta WHERE post_id IN (SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%');" | Out-Null
        Invoke-MysqlSql "DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '${MarkerSlugPrefix}%';" | Out-Null
        if ($adminProfileBackup.display_name) {
            $escapedName = $adminProfileBackup.display_name.Replace("'", "''")
            Invoke-MysqlSql "UPDATE ${TablePrefix}users SET display_name='$escapedName' WHERE ID=$adminId;" | Out-Null
        }
        foreach ($key in $metaKeys) {
            $escapedValue = if ($null -ne $adminProfileBackup["meta_$key"]) { $adminProfileBackup["meta_$key"].Replace("'", "''") } else { $null }
            if ($adminProfileBackup["metaExists_$key"]) {
                Invoke-MysqlSql "UPDATE ${TablePrefix}usermeta SET meta_value='$escapedValue' WHERE user_id=$adminId AND meta_key='$key';" | Out-Null
            } else {
                Invoke-MysqlSql "DELETE FROM ${TablePrefix}usermeta WHERE user_id=$adminId AND meta_key='$key';" | Out-Null
            }
        }
    } finally {
        if ($originalHash) {
            $escapedOriginal = $originalHash.Replace("'", "''")
            Invoke-MysqlSql "UPDATE ${TablePrefix}users SET user_pass='$escapedOriginal' WHERE ID=1;" | Out-Null
        }
    }
}

# 22. 基线回退核验
$usersAfter = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}users;"
Assert-True ($usersAfter -eq $baselineUsers) "用户数量回退基线（基线 $baselineUsers，当前 $usersAfter）"
$hashAfter = Get-Text "SELECT user_pass FROM ${TablePrefix}users WHERE ID=1;"
Assert-True ($hashAfter.Trim() -eq $originalHash) "user_pass 回退原值"

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "全部回归用例通过。" -ForegroundColor Green
    exit 0
} else {
    Write-Host "共 $($failures.Count) 项失败：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
    exit 1
}
