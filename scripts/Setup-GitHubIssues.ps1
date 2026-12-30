# 远端 GitHub Issue 台账落地脚本（认证就绪后执行）。
# 前置：gh auth login 完成，或 GH_TOKEN 环境变量已配置（repo 范围即可）。
# 幂等：标签 / 里程碑 / Issue 先查重，已存在则跳过，不重复创建。
# POST 一律走 JSON body（临时文件 --input），避免命令行参数中文编码与 labels 数组序列化问题。
# 不在脚本内写任何令牌；凭据走 gh 登录态或 GH_TOKEN 环境变量。

$ErrorActionPreference = 'Stop'
$Repo = 'dukeJuniorYang/wordpress-rust'

function Invoke-GhJson([string]$Uri) {
    $raw = gh api $Uri 2>$null
    if (-not $raw) { return @() }
    return ($raw | ConvertFrom-Json)
}

function Invoke-GhPostJson([string]$Uri, [object]$Payload) {
    $json = $Payload | ConvertTo-Json -Depth 6
    $tmp = [System.IO.Path]::GetTempFileName()
    try {
        [System.IO.File]::WriteAllText($tmp, $json, [System.Text.UTF8Encoding]::new($false))
        gh api $Uri --method POST --input $tmp
    } finally {
        Remove-Item $tmp -Force -ErrorAction SilentlyContinue
    }
}

# 1) 标签（模块标签；优先级标签后续按需补充）。
$labels = @(
    @{ name = 'comments'; color = '0E8A16'; description = '评论提交、回读、审核与计数' },
    @{ name = 'auth'; color = '5319E7'; description = '鉴权、会话与权限边界' },
    @{ name = 'security'; color = 'B60205'; description = 'IP/采集口径与安全脱敏' },
    @{ name = 'audit'; color = 'D93F0B'; description = '评论审核 / 黑名单 / 超链接阈值规则' },
    @{ name = 'slug'; color = '1D76DB'; description = 'slug 转写与多语言处理' },
    @{ name = 'media'; color = '5319E7'; description = '附件 / 图片 / 媒体设置' },
    @{ name = 'posts'; color = '0E8A16'; description = '文章 / 页面 / 修订版本' },
    @{ name = 'settings'; color = '0075CA'; description = '站点设置项配置化' },
    @{ name = 'boundary'; color = '8B949E'; description = '既定边界外，按需立项' }
)

$existingLabels = (Invoke-GhJson "repos/$Repo/labels") | ForEach-Object { $_.name }
foreach ($l in $labels) {
    if ($existingLabels -notcontains $l.name) {
        Invoke-GhPostJson "repos/$Repo/labels" $l
        Write-Output "标签已建: $($l.name)"
    } else {
        Write-Output "标签已存在: $($l.name)"
    }
}

# 2) 里程碑（与 Setup-GitHubRemote.ps1 口径一致），返回 title -> number 映射。
$milestones = @(
    @{ title = '后续切片 · 评论/作者/权限增强'; description = '评论豁免组合、XFF 解析、403 细分、评论审核规则、定时发布等延后项' },
    @{ title = '后续切片 · 媒体与设置增强'; description = 'slug 多语言转写、媒体尺寸配置化、修订回滚/差异高亮等' },
    @{ title = '边界外 · F13 按需立项'; description = '嵌套回复/邮件通知/pingback、完整用户体系、主题/菜单/插件/多站点' }
)

$existingMilestones = Invoke-GhJson "repos/$Repo/milestones?state=all"
$milestoneNumber = @{}
foreach ($m in $milestones) {
    $hit = $existingMilestones | Where-Object { $_.title -eq $m.title } | Select-Object -First 1
    if (-not $hit) {
        Invoke-GhPostJson "repos/$Repo/milestones" $m
        $hit = (Invoke-GhJson "repos/$Repo/milestones?state=all") | Where-Object { $_.title -eq $m.title } | Select-Object -First 1
    }
    $milestoneNumber[$m.title] = $hit.number
    Write-Output "里程碑: $($m.title) = #$($hit.number)"
}

# 3) Issue 台账（本仓延后 / 边界项；已完成切片不再建 Issue）。
$issues = @(
    @{
        title = '评论豁免按 author+email 组合与注册用户 user_id 口径补齐'
        labels = @('comments', 'auth')
        milestone = '后续切片 · 评论/作者/权限增强'
        body = "Q1：注册用户按 email 命中后 user_id 查已批准；未命中按 author+email 组合；IP 不参与匹配；一期 author 匹配口径需对齐 WordPress 评论豁免规则。"
    },
    @{
        title = 'X-Forwarded-For 解析与 IP 采集'
        labels = @('comments', 'security')
        milestone = '后续切片 · 评论/作者/权限增强'
        body = "Q6：一期取直连 IP；XFF 代理链解析列入后续；对外继续对 IP 去敏，不回显真实地址。"
    },
    @{
        title = '越权 403 状态码细分'
        labels = @('auth')
        milestone = '后续切片 · 评论/作者/权限增强'
        body = "Q8：一期越权沿用 401 + 跳登录；403 细分（已认证无权限）列入后续，区分未登录与已登录越权。"
    },
    @{
        title = '评论黑名单 / 超链接阈值标记规则'
        labels = @('comments', 'audit')
        milestone = '后续切片 · 评论/作者/权限增强'
        body = "Q2：comment_max_links、disallowed_keys / 旧 blacklist 命中标 spam/trash 的写侧规则延后；Q3 关键词匹配口径已固定。"
    },
    @{
        title = '定时文章调度（future → publish 自动转换）'
        labels = @('posts')
        milestone = '后续切片 · 评论/作者/权限增强'
        body = "Q14：一期不引入进程内调度器；到期自动发布由外部触发或后续迭代接入，先留接缝。"
    },
    @{
        title = '西里尔 / 希腊 slug 转写'
        labels = @('slug')
        milestone = '后续切片 · 媒体与设置增强'
        body = "Q4：一期 Latin-1 重音转写；西里尔 / 希腊字符转写后续补全。"
    },
    @{
        title = '媒体尺寸阈值配置化'
        labels = @('media', 'settings')
        milestone = '后续切片 · 媒体与设置增强'
        body = "Q12：thumbnail / medium / large 宽高当前硬编码 150 / 300 / 1024；改为 option 配置化列入后续。"
    },
    @{
        title = '修订版本回滚 / 差异高亮 / 作者时间线对比'
        labels = @('posts')
        milestone = '后续切片 · 媒体与设置增强'
        body = "T-11-7 边界：已留修订快照与对比视图；回滚、差异高亮、作者 / 时间线对比列入后续。"
    },
    @{
        title = '评论嵌套回复、邮件通知、pingback / trackback'
        labels = @('comments', 'boundary')
        milestone = '边界外 · F13 按需立项'
        body = "既定边界：嵌套回复、邮件通知、pingback/trackback 暂缓；需求明确后立项。"
    },
    @{
        title = '用户注册、记住我、找回密码、验证码、Secure Cookie'
        labels = @('auth', 'boundary')
        milestone = '边界外 · F13 按需立项'
        body = "一期仅最小鉴权与会话；完整用户体系（注册、记住我、找回密码、验证码、Secure Cookie）后续按需立项。"
    },
    @{
        title = '主题 / 菜单 / 组件、插件体系、多站点、第三方插件表'
        labels = @('boundary')
        milestone = '边界外 · F13 按需立项'
        body = "E-05 / E-06 既定边界；主题、菜单、组件、插件体系、多站点、第三方插件与电商/SEO 数据，扩大范围后再立项。"
    }
)

$existingIssues = Invoke-GhJson "repos/$Repo/issues?state=all" | ForEach-Object { $_.title }
foreach ($i in $issues) {
    if ($existingIssues -contains $i.title) {
        Write-Output "Issue 已存在: $($i.title)"
        continue
    }
    $payload = [ordered]@{
        title    = $i.title
        body     = $i.body
        labels   = $i.labels
        milestone = $milestoneNumber[$i.milestone]
    }
    Invoke-GhPostJson "repos/$Repo/issues" $payload
    Write-Output "Issue 已建: $($i.title)"
}

Write-Output "`n台账落地完成。看板（Projects v2）在网页新建后配 Status 列：Backlog / In Progress / Review / Done。"
