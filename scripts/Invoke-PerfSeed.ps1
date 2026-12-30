<#
.SYNOPSIS
  性能基线用高量样本灌入 / 清理脚本（直接写真实 MySQL，不经过应用写校验）。

.DESCRIPTION
  为 `docs/15` 性能基线造一批可识别的压测数据：文章、评论、附件、分类术语，并挂术语关系；
  所有种子行用 slug / 名称前缀 `perf-seed` 标记，清理模式只删除标记行，保留基线数据。

  口径对齐 `src/repo.rs` 的插入列：NOT NULL 列显式绑定，不依赖严格模式默认值；
  附件只落记录与 `_wp_attached_file` / alt 元数据，不写物理文件（媒体列表 LEFT JOIN 可容错）。

  注意：本脚本直连数据库批量写，不做应用层校验；仅用于本地性能基线，不用于生产数据导入。

.PARAMETER Teardown
  只清理全部 `perf-seed` 标记行并回退基线计数；默认模式为灌入样本。

.PARAMETER PostCount
  灌入的压测文章数（post_type=post，publish）。

.PARAMETER CommentCount
  灌入的评论数（comment_type=comment，approved=1），按文章轮询分配。

.PARAMETER AttachmentCount
  灌入的附件记录数（post_type=attachment，image/png）。

.PARAMETER TermCount
  灌入的分类术语数（taxonomy=category），文章轮询挂接。

.EXAMPLE
  pwsh -File scripts/Invoke-PerfSeed.ps1
  pwsh -File scripts/Invoke-PerfSeed.ps1 -PostCount 1000 -CommentCount 5000
  pwsh -File scripts/Invoke-PerfSeed.ps1 -Teardown
#>

[CmdletBinding()]
param(
    [switch]$Teardown,
    [int]$PostCount = 500,
    [int]$CommentCount = 2000,
    [int]$AttachmentCount = 100,
    [int]$TermCount = 20,
    [string]$Container = "wordpress-rust-db",
    [string]$DbName = "wordpress_rust",
    [string]$DbRootPassword = "root_local_pw_2026",
    [string]$TablePrefix = "wp_",
    [string]$Marker = "perf-seed"
)

$ErrorActionPreference = "Stop"

function Invoke-MysqlSql([string]$sql) {
    $mysqlArgs = @(
        "exec", "-i", $Container, "mysql",
        "-u", "root", "-p$DbRootPassword", $DbName,
        "--default-character-set=utf8mb4"
    )
    $sql | & docker @mysqlArgs
}

function Get-Scalar([string]$sql) {
    $line = Invoke-MysqlSql $sql | Select-Object -Last 1
    if ($line -match '^\s*(\d+)\s*$') { return [int64]$Matches[1] }
    return 0
}

function Get-Counts {
    $posts = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='post';"
    $attachments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}posts WHERE post_type='attachment';"
    $comments = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}comments WHERE comment_type='comment';"
    $terms = Get-Scalar "SELECT COUNT(*) FROM ${TablePrefix}terms;"
    [pscustomobject]@{ Posts = $posts; Attachments = $attachments; Comments = $comments; Terms = $terms }
}

function Invoke-Cleanup {
    Write-Host "==> 清理 perf-seed 标记行" -ForegroundColor Cyan
    # 先清依赖：元数据、术语关系、评论，再删文章/附件记录。
    Invoke-MysqlSql @"
DELETE pm FROM ${TablePrefix}postmeta pm
JOIN ${TablePrefix}posts p ON pm.post_id = p.ID
WHERE p.post_name LIKE '${Marker}-%';
"@ | Out-Null

    Invoke-MysqlSql @"
DELETE tr FROM ${TablePrefix}term_relationships tr
JOIN ${TablePrefix}posts p ON tr.object_id = p.ID
WHERE p.post_name LIKE '${Marker}-%';
"@ | Out-Null

    Invoke-MysqlSql @"
DELETE c FROM ${TablePrefix}comments c
JOIN ${TablePrefix}posts p ON c.comment_post_ID = p.ID
WHERE p.post_name LIKE '${Marker}-%';
"@ | Out-Null

    Invoke-MysqlSql @"
DELETE FROM ${TablePrefix}posts WHERE post_name LIKE '${Marker}-%';
"@ | Out-Null

    # 清种子分类的关系、分类法、术语。
    Invoke-MysqlSql @"
DELETE tr FROM ${TablePrefix}term_relationships tr
JOIN ${TablePrefix}term_taxonomy tt ON tr.term_taxonomy_id = tt.term_taxonomy_id
JOIN ${TablePrefix}terms t ON tt.term_id = t.term_id
WHERE t.slug LIKE '${Marker}-cat-%';
"@ | Out-Null

    Invoke-MysqlSql @"
DELETE tt FROM ${TablePrefix}term_taxonomy tt
JOIN ${TablePrefix}terms t ON tt.term_id = t.term_id
WHERE t.slug LIKE '${Marker}-cat-%';
"@ | Out-Null

    Invoke-MysqlSql @"
DELETE FROM ${TablePrefix}terms WHERE slug LIKE '${Marker}-cat-%';
"@ | Out-Null
}

$before = Get-Counts
Write-Host ("基线计数：文章 {0}，附件 {1}，评论 {2}，术语 {3}" -f $before.Posts, $before.Attachments, $before.Comments, $before.Terms)

if ($Teardown) {
    Invoke-Cleanup
    $after = Get-Counts
    Write-Host ("清理后计数：文章 {0}，附件 {1}，评论 {2}，术语 {3}" -f $after.Posts, $after.Attachments, $after.Comments, $after.Terms)
    $mismatch = ($after.Posts -ne $before.Posts) -or ($after.Attachments -ne $before.Attachments) -or ($after.Comments -ne $before.Comments) -or ($after.Terms -ne $before.Terms)
    if ($mismatch) {
        Write-Host "[FAIL] 清理后未回退基线" -ForegroundColor Red
        exit 1
    }
    Write-Host "清理完成，已回退基线。" -ForegroundColor Green
    exit 0
}

# 重复灌入前先清一次残留，保证可复跑。
Invoke-Cleanup

# 1. 种子分类术语。
$termRows = 1..$TermCount | ForEach-Object {
    $slug = "${Marker}-cat-$_"
    $name = "压测分类 $_"
    "('$name', '$slug', 0)"
}
Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}terms (name, slug, term_group) VALUES $($termRows -join ",");
"@ | Out-Null

Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}term_taxonomy (term_id, taxonomy, description, parent, count)
SELECT t.term_id, 'category', '', 0, 0
FROM ${TablePrefix}terms t WHERE t.slug LIKE '${Marker}-cat-%';
"@ | Out-Null

# 2. 种子文章（批量 100 行一条 INSERT，避免单条语句过大）。
$content = ("压测正文段落。" * 40)
$chunk = 100
for ($start = 0; $start -lt $PostCount; $start += $chunk) {
    $size = [Math]::Min($chunk, $PostCount - $start)
    $rows = 1..$size | ForEach-Object {
        $n = $start + $_
        $slug = "${Marker}-post-$n"
        $title = "压测文章 $n"
        $excerpt = "压测摘要 $n"
        "('1', NOW() - INTERVAL $n SECOND, NOW() - INTERVAL $n SECOND, '$content', '$title', '$excerpt', 'publish', 'open', '', '$slug', '', '', NOW() - INTERVAL $n SECOND, NOW() - INTERVAL $n SECOND, '', 0, '', 0, 'post', '', 0, 'open')"
    }
    Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, post_password, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count, ping_status)
VALUES $($rows -join ",");
"@ | Out-Null
}

# 取种子文章 ID 列表，用于评论分配与术语挂接。
$postIds = @()
$idLines = Invoke-MysqlSql "SELECT ID FROM ${TablePrefix}posts WHERE post_name LIKE '${Marker}-post-%' ORDER BY ID;"
foreach ($line in $idLines) {
    if ($line -match '^\s*(\d+)\s*$') { $postIds += [int64]$Matches[1] }
}
if ($postIds.Count -ne $PostCount) {
    Write-Host "[FAIL] 种子文章数不符：预期 $PostCount，实际 $($postIds.Count)" -ForegroundColor Red
    exit 1
}

# 3. 种子分类术语 ID 列表（轮询挂接文章）。
$taxIds = @()
$taxLines = Invoke-MysqlSql "SELECT tt.term_taxonomy_id FROM ${TablePrefix}term_taxonomy tt JOIN ${TablePrefix}terms t ON tt.term_id = t.term_id WHERE t.slug LIKE '${Marker}-cat-%' ORDER BY tt.term_taxonomy_id;"
foreach ($line in $taxLines) {
    if ($line -match '^\s*(\d+)\s*$') { $taxIds += [int64]$Matches[1] }
}

# 4. 文章挂接种子分类（轮询）。
if ($taxIds.Count -gt 0) {
    $relRows = @()
    for ($i = 0; $i -lt $postIds.Count; $i++) {
        $taxId = $taxIds[$i % $taxIds.Count]
        $relRows += "($($postIds[$i]), $taxId, 0)"
    }
    # 分批插入关系。
    for ($start = 0; $start -lt $relRows.Count; $start += $chunk) {
        $part = $relRows[$start..([Math]::Min($start + $chunk - 1, $relRows.Count - 1))]
        Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}term_relationships (object_id, term_taxonomy_id, term_order) VALUES $($part -join ",");
"@ | Out-Null
    }
    # 更新分类 count。
    Invoke-MysqlSql @"
UPDATE ${TablePrefix}term_taxonomy tt
JOIN ${TablePrefix}terms t ON tt.term_id = t.term_id
SET tt.count = (SELECT COUNT(*) FROM ${TablePrefix}term_relationships tr WHERE tr.term_taxonomy_id = tt.term_taxonomy_id)
WHERE t.slug LIKE '${Marker}-cat-%';
"@ | Out-Null
}

# 5. 种子评论（轮询分配到种子文章）。
$commentsPerPost = [Math]::Ceiling($CommentCount / [Math]::Max(1, $postIds.Count))
for ($start = 0; $start -lt $CommentCount; $start += $chunk) {
    $size = [Math]::Min($chunk, $CommentCount - $start)
    $rows = 1..$size | ForEach-Object {
        $n = $start + $_
        $postId = $postIds[$n % $postIds.Count]
        $author = "压测读者 $n"
        $email = "reader$n@example.com"
        $url = "https://example.com/$n"
        $ip = "10.0.$([Math]::Floor($n / 256)).$($n % 256)"
        $content = "压测评论内容 $n"
        "($postId, '$author', '$email', '$url', '$ip', NOW() - INTERVAL $n SECOND, NOW() - INTERVAL $n SECOND, '$content', 0, '1', 'perf-seed-agent', 'comment', 0, 0)"
    }
    Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}comments (comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_ip, comment_date, comment_date_gmt, comment_content, comment_karma, comment_approved, comment_agent, comment_type, comment_parent, user_id)
VALUES $($rows -join ",");
"@ | Out-Null
}

# 回填文章 comment_count（按实际已审评论数）。
Invoke-MysqlSql @"
UPDATE ${TablePrefix}posts p
SET p.comment_count = (
    SELECT COUNT(*) FROM ${TablePrefix}comments c
    WHERE c.comment_post_ID = p.ID AND c.comment_approved = '1' AND c.comment_type = 'comment'
)
WHERE p.post_name LIKE '${Marker}-post-%';
"@ | Out-Null

# 6. 种子附件记录（不写物理文件），再按 slug 集合回填元数据。
for ($i = 1; $i -le $AttachmentCount; $i++) {
    $slug = "${Marker}-attachment-$i"
    $title = "压测附件 $i"
    Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}posts (post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, post_password, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count, ping_status)
VALUES (1, NOW(), NOW(), '', '$title', '', 'inherit', 'open', '', '$slug', '', '', NOW(), NOW(), '', 0, '', 0, 'attachment', 'image/png', 0, 'open');
"@ | Out-Null
}

Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}postmeta (post_id, meta_key, meta_value)
SELECT p.ID, '_wp_attached_file', CONCAT('2026/12/', p.post_name, '.png')
FROM ${TablePrefix}posts p WHERE p.post_name LIKE '${Marker}-attachment-%';
"@ | Out-Null

Invoke-MysqlSql @"
INSERT INTO ${TablePrefix}postmeta (post_id, meta_key, meta_value)
SELECT p.ID, '_wp_attachment_image_alt', CONCAT('压测附件替代文本 ', p.post_name)
FROM ${TablePrefix}posts p WHERE p.post_name LIKE '${Marker}-attachment-%';
"@ | Out-Null

$after = Get-Counts
Write-Host ("灌入后计数：文章 {0}，附件 {1}，评论 {2}，术语 {3}" -f $after.Posts, $after.Attachments, $after.Comments, $after.Terms)
Write-Host "样本灌入完成。" -ForegroundColor Green
