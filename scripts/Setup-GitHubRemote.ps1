# 远端 GitHub 落地脚本（认证就绪后执行）。
# 前置：gh auth login 完成，或 GH_TOKEN 环境变量已配置（repo 范围即可；本脚本不推送 workflow）。
# 本脚本只做远端配置：master 分支保护、里程碑；Issue/标签台账见 Setup-GitHubIssues.ps1。
# 幂等：里程碑先查重再建；保护规则 PUT 为覆盖语义，可重复执行。
# 不在脚本内写任何令牌；凭据走 gh 登录态或 GH_TOKEN 环境变量。

$ErrorActionPreference = 'Stop'
$Repo = 'dukeJuniorYang/wordpress-rust'
$DefaultBranch = 'master'

function Invoke-GhJson([string]$Uri) {
    $raw = gh api $Uri 2>$null
    if (-not $raw) { return @() }
    return ($raw | ConvertFrom-Json)
}

function Invoke-GhBody([string]$Uri, [string]$Method, [object]$Payload) {
    $json = $Payload | ConvertTo-Json -Depth 6
    $tmp = [System.IO.Path]::GetTempFileName()
    try {
        [System.IO.File]::WriteAllText($tmp, $json, [System.Text.UTF8Encoding]::new($false))
        gh api $Uri --method $Method --input $tmp
    } finally {
        Remove-Item $tmp -Force -ErrorAction SilentlyContinue
    }
}

# 1) 确认仓库存在且为公开
gh repo view $Repo --json name,visibility,defaultBranchRef

# 2) master 分支保护：必过静态门禁检查（check run 名 = job id: static）、禁止强推 / 删除、评审 stale 清除。
$protection = [ordered]@{
    required_status_checks = [ordered]@{ strict = $true; contexts = @('static') }
    enforce_admins = $false
    required_pull_request_reviews = [ordered]@{
        dismiss_stale_reviews_on_push = $true
        require_code_owner_reviews = $false
        required_approving_review_count = 1
    }
    restrictions = $null
    required_linear_history = $false
    allow_force_pushes = $false
    allow_deletions = $false
    block_creations = $false
    required_conversation_resolution = $true
}
Invoke-GhBody "repos/$Repo/branches/$DefaultBranch/protection" 'PUT' $protection

# 3) 里程碑（对齐 F12 工程化收口与后续边界切片），先查重再建，避免 422 中断。
$milestones = @(
    @{ title = 'F12 工程化收口'; description = 'schema 迁移、错误码、崩溃日志、性能基线、连接池配置、CI 编排与回归脚本接缝' },
    @{ title = '后续切片 · 评论/作者/权限增强'; description = '评论豁免组合、XFF 解析、403 细分、评论审核规则、定时发布等延后项' },
    @{ title = '后续切片 · 媒体与设置增强'; description = 'slug 多语言转写、媒体尺寸配置化、修订回滚/差异高亮等' },
    @{ title = '边界外 · F13 按需立项'; description = '主题/菜单/组件、插件体系、多站点、第三方插件与电商/SEO 数据' }
)

$existingMilestones = Invoke-GhJson "repos/$Repo/milestones?state=all"
foreach ($m in $milestones) {
    $hit = $existingMilestones | Where-Object { $_.title -eq $m.title } | Select-Object -First 1
    if ($hit) {
        Write-Output "里程碑已存在: $($m.title) = #$($hit.number)"
    } else {
        Invoke-GhBody "repos/$Repo/milestones" 'POST' $m
        Write-Output "里程碑已建: $($m.title)"
    }
}

# 4) Projects 看板列建议：Backlog / In Progress / Review / Done（v2 看板在网页新建后配 Status 字段）。
Write-Output '看板列建议：Backlog / In Progress / Review / Done'
