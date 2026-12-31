-- WordPress 7.2 口径最小样例库（MySQL 8.4 / utf8mb4，表前缀 wp_）
-- 与 data/sample-data.json 同口径，用于 Rust 读取层真实库验收。
-- 注意：本文件不含真实密码哈希；user_pass 为占位。
--
-- 用途：CI（S2 真实库回归）的受控基线。本地开发用的 docker/init/*.sql 导出仍被 .gitignore 排除，
-- 只留这份 curated 版本入库，保证 runner 每轮都能从零重建同一套 schema + 样例数据。
-- 本文件不在 docker-compose 的 ./init 挂载目录内，本地起容器不会重复执行。

SET NAMES utf8mb4;
SET FOREIGN_KEY_CHECKS = 0;

-- ============ 站点选项 ============
CREATE TABLE IF NOT EXISTS wp_options (
  option_id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  option_name VARCHAR(191) NOT NULL,
  option_value LONGTEXT NOT NULL,
  autoload VARCHAR(20) NOT NULL DEFAULT 'yes',
  PRIMARY KEY (option_id),
  UNIQUE KEY option_name (option_name)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_options (option_name, option_value, autoload) VALUES
('blogname', 'WP Rust Demo', 'yes'),
('blogdescription', '一个最小 WordPress 复刻样本', 'yes'),
('home', 'http://localhost:8080', 'yes'),
('siteurl', 'http://localhost:8080', 'yes'),
('posts_per_page', '10', 'yes'),
('permalink_structure', '/%postname%/', 'yes'),
('category_base', 'category', 'yes'),
('tag_base', 'tag', 'yes'),
('timezone_string', 'Asia/Shanghai', 'yes'),
('gmt_offset', '8', 'yes'),
('date_format', 'Y-m-d', 'yes'),
('time_format', 'H:i', 'yes'),
('comments_per_page', '50', 'yes'),
('comment_order', 'asc', 'yes'),
('thread_comments', '1', 'yes'),
('thread_comments_depth', '5', 'yes'),
('show_on_front', 'posts', 'yes'),
('page_on_front', '0', 'yes'),
('page_for_posts', '0', 'yes'),
('default_category', '1', 'yes');

-- ============ 用户 ============
CREATE TABLE IF NOT EXISTS wp_users (
  ID BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_login VARCHAR(60) NOT NULL DEFAULT '',
  user_pass VARCHAR(255) NOT NULL DEFAULT '',
  user_nicename VARCHAR(60) NOT NULL DEFAULT '',
  user_email VARCHAR(100) NOT NULL DEFAULT '',
  user_url VARCHAR(100) NOT NULL DEFAULT '',
  user_registered DATETIME NOT NULL,
  display_name VARCHAR(250) NOT NULL DEFAULT '',
  PRIMARY KEY (ID),
  KEY user_login (user_login),
  KEY user_nicename (user_nicename)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_users (ID, user_login, user_pass, user_nicename, user_email, user_url, user_registered, display_name) VALUES
(1, 'admin', 'PLACEHOLDER_NOT_A_REAL_HASH', 'admin', 'admin@example.test', '', '2026-01-01 09:00:00', '站点管理员');

-- ============ 用户元数据（角色能力 / 昵称 / 名 / 姓） ============
CREATE TABLE IF NOT EXISTS wp_usermeta (
  umeta_id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  meta_key VARCHAR(255) NOT NULL DEFAULT '',
  meta_value LONGTEXT NOT NULL,
  PRIMARY KEY (umeta_id),
  KEY user_id (user_id),
  KEY meta_key (meta_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_usermeta (user_id, meta_key, meta_value) VALUES
(1, 'wp_capabilities', 'a:1:{s:13:"administrator";b:1;}'),
(1, 'nickname', '站点管理员'),
(1, 'first_name', '站点'),
(1, 'last_name', '管理员');

-- ============ 找回密码一次性令牌 ============
CREATE TABLE IF NOT EXISTS wp_password_reset_tokens (
  token VARCHAR(64) NOT NULL PRIMARY KEY,
  user_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  expires_at BIGINT NOT NULL DEFAULT 0,
  KEY user_id (user_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- ============ 分类 / 标签 ============
CREATE TABLE IF NOT EXISTS wp_terms (
  term_id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  name VARCHAR(200) NOT NULL DEFAULT '',
  slug VARCHAR(200) NOT NULL DEFAULT '',
  term_group BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (term_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS wp_term_taxonomy (
  term_taxonomy_id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  term_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  taxonomy VARCHAR(32) NOT NULL DEFAULT '',
  description LONGTEXT NOT NULL,
  parent BIGINT UNSIGNED NOT NULL DEFAULT 0,
  count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (term_taxonomy_id),
  KEY term_id (term_id),
  KEY taxonomy (taxonomy)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_terms (term_id, name, slug, term_group) VALUES
(1, '未分类', 'uncategorized', 0),
(2, 'Rust', 'rust', 0),
(3, 'WordPress', 'wordpress', 0);

INSERT INTO wp_term_taxonomy (term_taxonomy_id, term_id, taxonomy, description, parent, count) VALUES
(1, 1, 'category', '默认分类', 0, 3),
(2, 2, 'post_tag', '', 0, 2),
(3, 3, 'post_tag', '', 0, 2);

-- ============ 文章 / 页面 / 附件 ============
CREATE TABLE IF NOT EXISTS wp_posts (
  ID BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  post_author BIGINT UNSIGNED NOT NULL DEFAULT 0,
  post_date DATETIME NOT NULL,
  post_date_gmt DATETIME NOT NULL,
  post_content LONGTEXT NOT NULL,
  post_title TEXT NOT NULL,
  post_excerpt TEXT NOT NULL,
  post_status VARCHAR(20) NOT NULL DEFAULT 'publish',
  comment_status VARCHAR(20) NOT NULL DEFAULT 'open',
  ping_status VARCHAR(20) NOT NULL DEFAULT 'open',
  post_password VARCHAR(20) NOT NULL DEFAULT '',
  post_name VARCHAR(200) NOT NULL,
  to_ping TEXT NOT NULL,
  pinged TEXT NOT NULL,
  post_modified DATETIME NOT NULL,
  post_modified_gmt DATETIME NOT NULL,
  post_content_filtered LONGTEXT NOT NULL,
  post_parent BIGINT UNSIGNED NOT NULL DEFAULT 0,
  guid VARCHAR(255) NOT NULL DEFAULT '',
  menu_order INT NOT NULL DEFAULT 0,
  post_type VARCHAR(20) NOT NULL DEFAULT 'post',
  post_mime_type VARCHAR(100) NOT NULL DEFAULT '',
  comment_count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (ID),
  KEY post_name (post_name),
  KEY post_type (post_type),
  KEY post_parent (post_parent),
  KEY post_author (post_author),
  KEY type_status_date (post_type, post_status, post_date, ID)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_posts (ID, post_author, post_date, post_date_gmt, post_content, post_title, post_excerpt, post_status, comment_status, ping_status, post_name, to_ping, pinged, post_modified, post_modified_gmt, post_content_filtered, post_parent, guid, menu_order, post_type, post_mime_type, comment_count) VALUES
(1, 1, '2026-01-03 10:00:00', '2026-01-03 02:00:00', '<p>这是第一篇示例文章，用于验证 Axum 读取 <code>wp_posts</code> 后输出文章列表与详情页。</p>', '欢迎使用 WordPress 复刻样本', '第一篇示例文章，验证文章列表链路。', 'publish', 'open', 'open', 'hello-wordpress-rust', '', '', '2026-01-03 10:00:00', '2026-01-03 02:00:00', '', 0, 'http://localhost:8080/?p=1', 0, 'post', '', 2),
(2, 1, '2026-01-02 09:30:00', '2026-01-02 01:30:00', '<p>第二篇文章用于核对标题、摘要、作者、日期和永久链接。</p>', '第二篇：核对文章字段', '核对文章字段与前台展示。', 'publish', 'open', 'open', 'second-post-fields', '', '', '2026-01-02 09:30:00', '2026-01-02 01:30:00', '', 0, 'http://localhost:8080/?p=2', 0, 'post', '', 1),
(3, 1, '2026-01-01 08:00:00', '2026-01-01 00:00:00', '<p>第三篇文章用于验证列表按发布时间倒序排列。</p>', '第三篇：最早发布的文章', '验证倒序排序。', 'publish', 'closed', 'open', 'third-post-oldest', '', '', '2026-01-01 08:00:00', '2026-01-01 00:00:00', '', 0, 'http://localhost:8080/?p=3', 0, 'post', '', 0),
(4, 1, '2026-01-04 11:00:00', '2026-01-04 03:00:00', '<p>这是草稿，前台文章列表不应出现。</p>', '一篇草稿文章', '草稿不应出现在前台。', 'draft', 'open', 'open', 'draft-post', '', '', '2026-01-04 11:00:00', '2026-01-04 03:00:00', '', 0, 'http://localhost:8080/?p=4', 0, 'post', '', 0),
(5, 1, '2026-01-05 11:00:00', '2026-01-05 03:00:00', '<p>这是独立页面，不应进入文章列表。</p>', '关于本站', '独立页面样例。', 'publish', 'closed', 'open', 'about-page', '', '', '2026-01-05 11:00:00', '2026-01-05 03:00:00', '', 0, 'http://localhost:8080/?page_id=5', 0, 'page', '', 0),
(6, 1, '2026-01-06 11:00:00', '2026-01-06 03:00:00', '<p>这是附件记录，不应进入文章列表。</p>', '封面图片', '', 'inherit', 'closed', 'open', 'cover-image', '', '', '2026-01-06 11:00:00', '2026-01-06 03:00:00', '', 1, 'http://localhost:8080/?attachment_id=6', 0, 'attachment', 'image/png', 0);

-- ============ 文章-分类标签关联 ============
CREATE TABLE IF NOT EXISTS wp_term_relationships (
  object_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  term_taxonomy_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  term_order INT NOT NULL DEFAULT 0,
  PRIMARY KEY (object_id, term_taxonomy_id),
  KEY term_taxonomy_id (term_taxonomy_id, object_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_term_relationships (object_id, term_taxonomy_id, term_order) VALUES
(1, 1, 0), (1, 2, 0), (1, 3, 0),
(2, 1, 0), (2, 2, 0),
(3, 1, 0), (3, 3, 0),
(4, 1, 0);

-- ============ 附件元数据 ============
CREATE TABLE IF NOT EXISTS wp_postmeta (
  meta_id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  post_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  meta_key VARCHAR(191) NOT NULL DEFAULT '',
  meta_value LONGTEXT NOT NULL,
  PRIMARY KEY (meta_id),
  KEY post_id (post_id, meta_key),
  KEY meta_key (meta_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_postmeta (meta_id, post_id, meta_key, meta_value) VALUES
(1, 1, '_thumbnail_id', '6'),
(2, 6, '_wp_attached_file', '2026/01/cover-image.png'),
(3, 6, '_wp_attachment_image_alt', '示例封面图');

-- ============ 评论 ============
CREATE TABLE IF NOT EXISTS wp_comments (
  comment_ID BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  comment_post_ID BIGINT UNSIGNED NOT NULL DEFAULT 0,
  comment_author VARCHAR(255) NOT NULL DEFAULT '',
  comment_author_email VARCHAR(100) NOT NULL DEFAULT '',
  comment_author_url VARCHAR(200) NOT NULL DEFAULT '',
  comment_author_ip VARCHAR(100) NOT NULL DEFAULT '',
  comment_date DATETIME NOT NULL,
  comment_date_gmt DATETIME NOT NULL,
  comment_content TEXT NOT NULL,
  comment_karma INT NOT NULL DEFAULT 0,
  comment_approved VARCHAR(20) NOT NULL DEFAULT '1',
  comment_agent VARCHAR(255) NOT NULL DEFAULT '',
  comment_type VARCHAR(20) NOT NULL DEFAULT 'comment',
  comment_parent BIGINT UNSIGNED NOT NULL DEFAULT 0,
  user_id BIGINT UNSIGNED NOT NULL DEFAULT 0,
  PRIMARY KEY (comment_ID),
  KEY comment_post_ID (comment_post_ID),
  KEY comment_approved (comment_approved)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO wp_comments (comment_ID, comment_post_ID, comment_author, comment_author_email, comment_author_url, comment_author_ip, comment_date, comment_date_gmt, comment_content, comment_approved, comment_agent, comment_type, comment_parent, user_id) VALUES
(1, 1, '读者甲', 'reader-a@example.test', '', '127.0.0.1', '2026-01-03 12:00:00', '2026-01-03 04:00:00', '第一条已批准评论。', '1', 'sample-browser', 'comment', 0, 0),
(2, 1, '读者乙', 'reader-b@example.test', '', '127.0.0.1', '2026-01-03 13:00:00', '2026-01-03 05:00:00', '第二条已批准评论。', '1', 'sample-browser', 'comment', 0, 0),
(3, 2, '待审读者', 'reader-c@example.test', '', '127.0.0.1', '2026-01-02 10:00:00', '2026-01-02 02:00:00', '这条评论待审核，前台不应展示。', '0', 'sample-browser', 'comment', 0, 0);

SET FOREIGN_KEY_CHECKS = 1;
