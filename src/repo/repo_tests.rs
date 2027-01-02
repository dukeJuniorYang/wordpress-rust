use super::*;
use crate::config::AppConfig;
use crate::models::{AdminUserUpdate, CommentNotifyTargets, CommentVerdict, NewAdminUser};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DB_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn escape_like_escapes_wildcards_as_literals() {
    assert_eq!(escape_like("plain"), "plain");
    assert_eq!(escape_like("a_b%cd"), "a!_b!%cd");
    assert_eq!(escape_like("!bang"), "!!bang");
}

fn test_config() -> AppConfig {
    AppConfig::load().expect("测试环境应能加载默认配置")
}

async fn sqlite_repo() -> SqliteRepo {
    // 每个用例使用独立临时 SQLite 文件，避免并发测试共享同一样例库互相清空。
    let n = TEST_DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_path =
        std::env::temp_dir().join(format!("wp-rust-test-{}-{}.sqlite", std::process::id(), n));
    SqliteRepo::new_at(&test_config(), db_path)
        .await
        .expect("SQLite 临时库应能初始化并播种")
}

#[tokio::test]
async fn schema_version_is_recorded_and_migrate_is_idempotent() {
    let repo = sqlite_repo().await;

    let version = repo.schema_version().await.expect("读取 schema 版本失败");
    assert_eq!(version, crate::migrations::CURRENT_SCHEMA_VERSION);

    let realigned = repo.migrate_schema().await.expect("再次对齐迁移失败");
    assert_eq!(realigned, crate::migrations::CURRENT_SCHEMA_VERSION);
    assert_eq!(
        repo.schema_version().await.expect("迁移后读取版本失败"),
        crate::migrations::CURRENT_SCHEMA_VERSION
    );
}

#[tokio::test]
async fn site_options_returns_wp_defaults_when_missing_values() {
    let repo = sqlite_repo().await;
    let options = repo.site_options().await.expect("站点选项读取失败");

    assert_eq!(options.posts_per_page, 10);
    assert_eq!(options.comments_per_page, 50);
    assert_eq!(options.comment_order, "asc");
    assert_eq!(options.thread_comments_depth, 5);
    assert_eq!(options.show_on_front, "posts");
    assert_eq!(options.date_format, "Y-m-d");
    assert_eq!(options.time_format, "H:i");
    assert!(!options.home.is_empty());
    assert!(!options.site_url.is_empty());
    assert!(!options.comment_moderation);
    assert!(options.comment_previously_approved);
    assert!(options.moderation_keys.is_empty());
    assert_eq!(options.comment_max_links, 0);
    assert!(options.disallowed_keys.is_empty());
}

#[tokio::test]
async fn published_post_list_only_returns_published_post_type() {
    let repo = sqlite_repo().await;
    let posts = repo.list_posts(10, 0).await.expect("文章列表读取失败");

    assert_eq!(posts.len(), 3, "样例库应只返回 3 篇已发布文章");
    for post in &posts {
        assert_eq!(post.post_type, "post");
        assert_eq!(post.status, "publish");
        assert_eq!(post.parent_id, 0);
    }

    let total = repo.count_published_posts().await.expect("文章计数失败");
    assert_eq!(total, 3);
}

#[tokio::test]
async fn draft_and_page_are_not_public_posts() {
    let repo = sqlite_repo().await;

    assert!(
        repo.get_post_by_slug("draft-post")
            .await
            .expect("草稿查询失败")
            .is_none()
    );
    assert!(
        repo.get_page_by_slug("about-page")
            .await
            .expect("页面查询失败")
            .is_some()
    );
    assert!(
        repo.get_post_by_slug("about-page")
            .await
            .expect("页面按文章查询失败")
            .is_none()
    );
}

#[tokio::test]
async fn list_pages_orders_by_parent_menu_order_id() {
    let repo = sqlite_repo().await;

    let make = |slug: &str, parent_id: Option<i64>, menu_order: i64| {
        let slug = slug.to_string();
        PostWriteRequest {
            title: format!("层级 {slug}"),
            content: "正文".to_string(),
            excerpt: String::new(),
            slug,
            status: "publish".to_string(),
            post_type: "page".to_string(),
            author_id: Some(1),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id,
            menu_order: Some(menu_order),
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        }
    };

    let a = repo
        .upsert_post(&make("reg-page-a", Some(0), 5))
        .await
        .expect("页面 A 新建失败");
    let c = repo
        .upsert_post(&make("reg-page-c", Some(0), 2))
        .await
        .expect("页面 C 新建失败");
    let b = repo
        .upsert_post(&make("reg-page-b", Some(a), 0))
        .await
        .expect("页面 B 新建失败");

    let pages = repo.list_pages().await.expect("页面列表读取失败");
    let keys: Vec<(i64, i64, i64)> = pages
        .iter()
        .map(|p| (p.parent_id, p.menu_order, p.id))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "页面应按 post_parent、menu_order、ID 升序");

    let ids: Vec<i64> = pages.iter().map(|p| p.id).collect();
    assert!(ids.contains(&a) && ids.contains(&b) && ids.contains(&c));
    assert!(
        ids.iter().position(|&i| i == a).unwrap() < ids.iter().position(|&i| i == b).unwrap(),
        "子页面 B 应排在其父级 A 之后"
    );
}

#[tokio::test]
async fn detail_returns_published_post_with_terms_comments_and_thumbnail() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");

    let terms = repo
        .terms_for_post(post.id)
        .await
        .expect("文章分类标签读取失败");
    let comments = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("评论读取失败");
    let thumbnail = repo
        .thumbnail_for_post(post.id)
        .await
        .expect("封面图关联读取失败");

    assert!(terms.iter().any(|term| term.taxonomy == "category"));
    assert!(
        terms
            .iter()
            .any(|term| term.slug == "rust" || term.slug == "wordpress")
    );
    assert_eq!(comments.len(), 2, "待审评论不应进入前台评论列表");
    let thumbnail = thumbnail.expect("首篇文章应有封面图");
    assert_eq!(thumbnail.id, 6);
    assert!(thumbnail.file_path.contains("2026/01/cover-image.png"));
}

#[tokio::test]
async fn created_comment_appears_in_approved_list_and_updates_count() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");
    let before = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("评论读取失败");
    let before_count = post.comment_count;

    let comment_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: " 访客用户 ".to_string(),
                content: "一条测试留言".to_string(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("评论新建失败");
    assert!(comment_id > 0);

    let after = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("回读评论失败");
    assert_eq!(after.len(), before.len() + 1);
    let created = after
        .iter()
        .find(|c| c.id == comment_id)
        .expect("新评论应在已审列表");
    assert_eq!(created.author, "访客用户");
    assert_eq!(created.content, "一条测试留言");
    assert_eq!(created.approved, "1");

    let updated = repo
        .get_post_by_id(post.id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(updated.comment_count, before_count + 1);
}

#[tokio::test]
async fn public_comment_count_pagination_offset_and_parent_id() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");

    let total = repo
        .count_public_comments(post.id)
        .await
        .expect("公开评论计数失败");
    assert_eq!(total, 2);

    let first = repo
        .comments_for_post(post.id, "asc", 1, 0)
        .await
        .expect("首页评论读取失败");
    let second = repo
        .comments_for_post(post.id, "asc", 1, 1)
        .await
        .expect("次页评论读取失败");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first[0].id, second[0].id);
    assert!(first.iter().all(|c| c.parent_id == 0));
    assert!(second.iter().all(|c| c.parent_id == 0));
}

#[tokio::test]
async fn child_comment_persists_parent_and_comment_post_id_resolves_post() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");

    let parent_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "父评论者".into(),
                content: "父级留言".into(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("父评论落库失败");

    let child_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "子评论者".into(),
                content: "回复父级留言".into(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("子评论落库失败");

    let comments = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("评论回读失败");
    let parent = comments
        .iter()
        .find(|c| c.id == parent_id)
        .expect("父评论应在列表");
    let child = comments
        .iter()
        .find(|c| c.id == child_id)
        .expect("子评论应在列表");
    assert_eq!(parent.parent_id, 0);
    assert_eq!(child.parent_id, parent_id);

    assert_eq!(
        repo.comment_post_id(parent_id).await.expect("归属查询失败"),
        Some(post.id)
    );
    assert_eq!(
        repo.comment_post_id(child_id).await.expect("归属查询失败"),
        Some(post.id)
    );
    assert_eq!(
        repo.comment_post_id(i64::MAX)
            .await
            .expect("缺失归属查询失败"),
        None
    );
}

#[tokio::test]
async fn pending_comment_does_not_increment_count_and_history_reflects_approval() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");
    let before_count = post.comment_count;

    let pending_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: " 待审访客 ".to_string(),
                content: "待审留言".to_string(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Pending,
        )
        .await
        .expect("待审评论新建失败");

    let after = repo
        .get_post_by_id(post.id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(
        after.comment_count, before_count,
        "待审评论不应增加 comment_count"
    );

    let pending = repo
        .comment_admin_by_id(pending_id)
        .await
        .expect("评论回读失败")
        .expect("评论应存在");
    assert_eq!(pending.approved, "0");

    // 新作者在批准前没有已批准历史。
    assert!(
        !repo
            .has_approved_comment_history("待审访客", "")
            .await
            .expect("历史查询失败")
    );

    // 批准后该作者进入已批准历史，可供后续豁免判定使用。
    repo.set_comment_status(pending_id, CommentVerdict::Approved)
        .await
        .expect("批准失败");
    assert!(
        repo.has_approved_comment_history("待审访客", "")
            .await
            .expect("历史查询失败")
    );
}

#[tokio::test]
async fn spam_comment_is_persisted_and_not_counted_as_public() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");
    let baseline_count = post.comment_count;

    let spam_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "垃圾访客".into(),
                content: "viagra casino 广告".into(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Spam,
        )
        .await
        .expect("垃圾评论落库失败");

    let after = repo
        .get_post_by_id(post.id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(
        after.comment_count, baseline_count,
        "垃圾评论不应增加 comment_count"
    );

    let spam = repo
        .comment_admin_by_id(spam_id)
        .await
        .expect("评论回读失败")
        .expect("垃圾评论应存在");
    assert_eq!(spam.approved, "spam");

    // 前台公开评论列表不包含垃圾评论。
    let public = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("公开评论读取失败");
    assert!(public.iter().all(|c| c.id != spam_id));
}

#[tokio::test]
async fn comment_history_registered_user_matches_by_user_id() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章查询失败")
        .expect("首篇文章应存在");

    let uid = repo
        .create_admin_user(&NewAdminUser {
            user_login: "member_one".into(),
            user_email: "member@example.test".into(),
            display_name: "成员一号".into(),
            password_hash: "$P$dummy".into(),
            roles: vec!["subscriber".into()],
        })
        .await
        .expect("注册用户创建失败");

    repo.create_comment(
        &CommentWriteRequest {
            post_id: post.id,
            author: "成员A".into(),
            content: "成员留言".into(),
            email: Some("member@example.test".into()),
            url: None,
            comment_ip: None,
            agent: None,
            user_id: uid,
            parent_id: 0,
        },
        CommentVerdict::Approved,
    )
    .await
    .expect("成员评论落库失败");

    // 邮箱命中注册用户：按 user_id 豁免，不要求 author 与历史一致。
    let exempt = repo
        .has_approved_comment_history("另一个显示名", "member@example.test")
        .await
        .expect("历史查询失败");
    assert!(exempt, "注册用户按 user_id 已批准历史应豁免");

    // 另一已注册但从未发过已批准评论的用户不应豁免。
    repo.create_admin_user(&NewAdminUser {
        user_login: "member_two".into(),
        user_email: "other@example.test".into(),
        display_name: "成员二号".into(),
        password_hash: "$P$dummy".into(),
        roles: vec!["subscriber".into()],
    })
    .await
    .expect("第二个用户创建失败");
    let other_exempt = repo
        .has_approved_comment_history("另一个显示名", "other@example.test")
        .await
        .expect("历史查询失败");
    assert!(!other_exempt, "未发过已批准评论的注册用户不应豁免");
}

#[tokio::test]
async fn comment_history_guest_matches_author_and_email_pair() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章查询失败")
        .expect("首篇文章应存在");

    repo.create_comment(
        &CommentWriteRequest {
            post_id: post.id,
            author: "访客甲".into(),
            content: "组合留言".into(),
            email: Some("guest@example.test".into()),
            url: None,
            comment_ip: None,
            agent: None,
            user_id: 0,
            parent_id: 0,
        },
        CommentVerdict::Approved,
    )
    .await
    .expect("访客评论落库失败");

    let pair = repo
        .has_approved_comment_history("访客甲", "guest@example.test")
        .await
        .expect("历史查询失败");
    assert!(pair, "author+email 组合一致应豁免");

    let email_diff = repo
        .has_approved_comment_history("访客甲", "guest-other@example.test")
        .await
        .expect("历史查询失败");
    assert!(!email_diff, "author 同 email 不同不应豁免");

    let author_diff = repo
        .has_approved_comment_history("访客乙", "guest@example.test")
        .await
        .expect("历史查询失败");
    assert!(!author_diff, "email 同 author 不同不应豁免");
}

#[tokio::test]
async fn comment_history_empty_email_falls_back_to_author() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章查询失败")
        .expect("首篇文章应存在");

    repo.create_comment(
        &CommentWriteRequest {
            post_id: post.id,
            author: "空邮箱访客".into(),
            content: "无邮箱留言".into(),
            email: None,
            url: None,
            comment_ip: None,
            agent: None,
            user_id: 0,
            parent_id: 0,
        },
        CommentVerdict::Approved,
    )
    .await
    .expect("评论落库失败");

    let by_author = repo
        .has_approved_comment_history("空邮箱访客", "")
        .await
        .expect("历史查询失败");
    assert!(by_author, "email 空时按作者名单列豁免");

    let missing = repo
        .has_approved_comment_history("别的作者", "")
        .await
        .expect("历史查询失败");
    assert!(!missing, "作者名单列不匹配不应豁免");
}

#[tokio::test]
async fn admin_comment_list_filters_by_status_and_joins_post_title() {
    let repo = sqlite_repo().await;

    let total_all = repo
        .count_admin_comments(None)
        .await
        .expect("评论总数读取失败");
    let total_approved = repo
        .count_admin_comments(Some("1"))
        .await
        .expect("已审计数失败");
    let total_pending = repo
        .count_admin_comments(Some("0"))
        .await
        .expect("待审计数失败");
    assert_eq!(
        total_approved + total_pending,
        total_all,
        "已审+待审应等于全部评论"
    );
    assert!(total_all > 0, "样例库应存在评论");

    let all = repo
        .list_admin_comments(None, 100, 0)
        .await
        .expect("后台评论列表读取失败");
    assert_eq!(all.len() as i64, total_all);
    assert!(
        all.iter().any(|c| c.approved == "0"),
        "待审评论应出现在后台全部列表"
    );
    assert!(
        all.iter().all(|c| !c.post_title.is_empty()),
        "列表应带出所属文章标题"
    );

    let approved = repo
        .list_admin_comments(Some("1"), 100, 0)
        .await
        .expect("已审列表读取失败");
    assert_eq!(approved.len() as i64, total_approved);
    assert!(approved.iter().all(|c| c.approved == "1"));

    let pending = repo
        .list_admin_comments(Some("0"), 100, 0)
        .await
        .expect("待审列表读取失败");
    assert_eq!(pending.len() as i64, total_pending);
    assert!(pending.iter().all(|c| c.approved == "0"));
}

#[tokio::test]
async fn admin_comment_list_paginates_by_limit_and_offset() {
    let repo = sqlite_repo().await;
    let total = repo
        .count_admin_comments(None)
        .await
        .expect("评论总数读取失败");
    assert!(total >= 2, "分页断言需要至少两条评论");

    let first = repo
        .list_admin_comments(None, 1, 0)
        .await
        .expect("第一页读取失败");
    assert_eq!(first.len(), 1);
    let second = repo
        .list_admin_comments(None, 1, 1)
        .await
        .expect("第二页读取失败");
    assert_eq!(second.len(), (total - 1).min(1) as usize);
    assert_ne!(first[0].id, second[0].id, "分页条目不应重复");
}

#[tokio::test]
async fn approve_pending_comment_increments_post_count() {
    let repo = sqlite_repo().await;
    let pending = repo
        .list_admin_comments(Some("0"), 10, 0)
        .await
        .expect("待审列表读取失败");
    let target = pending.first().expect("样例库应有一条待审评论");
    let post_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    let count_before = post_before.comment_count;

    repo.set_comment_status(target.id, CommentVerdict::Approved)
        .await
        .expect("批准评论失败");

    let approved = repo
        .list_admin_comments(Some("1"), 50, 0)
        .await
        .expect("已审列表读取失败");
    let after = approved
        .iter()
        .find(|c| c.id == target.id)
        .expect("批准后应进入已审列表");
    assert_eq!(after.approved, "1");
    let post_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(post_after.comment_count, count_before + 1);
}

#[tokio::test]
async fn unapprove_approved_comment_decrements_post_count() {
    let repo = sqlite_repo().await;
    let approved = repo
        .list_admin_comments(Some("1"), 10, 0)
        .await
        .expect("已审列表读取失败");
    let target = approved.first().expect("样例库应有已审评论");
    let post_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    let count_before = post_before.comment_count;

    repo.set_comment_status(target.id, CommentVerdict::Pending)
        .await
        .expect("驳回评论失败");

    let pending = repo
        .list_admin_comments(Some("0"), 50, 0)
        .await
        .expect("待审列表读取失败");
    let after = pending
        .iter()
        .find(|c| c.id == target.id)
        .expect("驳回后应进入待审列表");
    assert_eq!(after.approved, "0");
    let post_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(post_after.comment_count, count_before - 1);
}

#[tokio::test]
async fn approve_is_idempotent_when_already_approved() {
    let repo = sqlite_repo().await;
    let approved = repo
        .list_admin_comments(Some("1"), 10, 0)
        .await
        .expect("已审列表读取失败");
    let target = approved.first().expect("样例库应有已审评论");
    let post_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    let count_before = post_before.comment_count;

    repo.set_comment_status(target.id, CommentVerdict::Approved)
        .await
        .expect("重复批准失败");

    let post_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(
        post_after.comment_count, count_before,
        "幂等操作不应重复计数"
    );
}

#[tokio::test]
async fn trash_comment_decrements_count_and_untrash_returns_to_pending() {
    let repo = sqlite_repo().await;
    let approved = repo
        .list_admin_comments(Some("1"), 10, 0)
        .await
        .expect("已审列表读取失败");
    let target = approved.first().expect("样例库应有已审评论");
    let count_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在")
        .comment_count;

    // 已批准 → 垃圾箱：落 `trash`，文章计数 -1（对齐 WP `wp_trash_comment()`）。
    repo.set_comment_status(target.id, CommentVerdict::Trash)
        .await
        .expect("移入垃圾箱失败");
    let trashed = repo
        .list_admin_comments(Some("trash"), 50, 0)
        .await
        .expect("垃圾箱列表读取失败");
    let after = trashed
        .iter()
        .find(|c| c.id == target.id)
        .expect("移入后应进入垃圾箱列表");
    assert_eq!(after.approved, "trash");
    let count_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在")
        .comment_count;
    assert_eq!(
        count_after,
        count_before - 1,
        "移入垃圾箱应扣减文章评论计数"
    );

    // 垃圾箱 → 待审（还原）：落 `0`，计数不再变动（对齐 WP `wp_untrash_comment()` 回到待审）。
    repo.set_comment_status(target.id, CommentVerdict::Pending)
        .await
        .expect("还原失败");
    let pending = repo
        .list_admin_comments(Some("0"), 50, 0)
        .await
        .expect("待审列表读取失败");
    assert!(
        pending.iter().any(|c| c.id == target.id),
        "还原后应回到待审列表"
    );
    let count_restored = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在")
        .comment_count;
    assert_eq!(count_restored, count_after, "还原为待审不应回补计数");
}

#[tokio::test]
async fn expired_trash_comment_is_removed_by_junk_cleanup() {
    let repo = sqlite_repo().await;
    let approved = repo
        .list_admin_comments(Some("1"), 10, 0)
        .await
        .expect("已审列表读取失败");
    let comment_id = approved.first().expect("样例库应有已审评论").id;
    repo.set_comment_status(comment_id, CommentVerdict::Trash)
        .await
        .expect("移入垃圾箱失败");
    // 落库时间提前到 2025-12-01，远超 30 天保留期（保留期从 `comment_date_gmt` 起算）。
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {} SET comment_date_gmt = '2025-12-01 00:00:00' WHERE comment_ID = ?",
        repo.comments
    )))
    .bind(comment_id)
    .execute(&repo.pool)
    .await
    .expect("回写评论时间失败");

    let removed = repo
        .delete_expired_junk_comments(30)
        .await
        .expect("清理垃圾箱评论失败");
    assert!(removed >= 1, "超期垃圾箱评论应被清理（实际 {removed}）");
    let left = repo
        .comment_admin_by_id(comment_id)
        .await
        .expect("评论回读失败");
    assert!(left.is_none(), "清理后评论不应再存在");
}

#[tokio::test]
async fn approve_missing_comment_returns_not_found() {
    let repo = sqlite_repo().await;
    let result = repo
        .set_comment_status(999999, CommentVerdict::Approved)
        .await;
    assert!(matches!(result, Err(RepoError::NotFound(_))));
}

#[tokio::test]
async fn update_comment_writes_back_author_and_content() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");
    let comment_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "原作者".to_string(),
                content: "原始内容".to_string(),
                email: None,
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("评论新建失败");

    repo.update_comment(comment_id, " 改后作者 ", "改后内容")
        .await
        .expect("评论编辑失败");

    let updated = repo
        .comment_admin_by_id(comment_id)
        .await
        .expect("评论回读失败")
        .expect("编辑后的评论应存在");
    assert_eq!(updated.author, "改后作者");
    assert_eq!(updated.content, "改后内容");

    repo.delete_comment(comment_id).await.expect("清理删除失败");
}

#[tokio::test]
async fn created_comment_persists_email_url_ip_agent_and_keeps_public_view_desensitized() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");

    let comment_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: " 落库访客 ".to_string(),
                content: "采集字段落库留言".to_string(),
                email: Some("visitor@example.test".to_string()),
                url: Some("https://example.test/~visitor".to_string()),
                comment_ip: Some("203.0.113.9".to_string()),
                agent: Some("rust-test-agent/1.0".to_string()),
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("评论新建失败");

    // 直接读库核对采集字段已落库；前台 / API 摘要结构不暴露邮箱、IP、UA。
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT comment_author_email AS email, comment_author_url AS url,
                  comment_author_IP AS ip, comment_agent AS agent
           FROM {comments} WHERE comment_ID = ?"#,
        comments = repo.comments,
    )))
    .bind(comment_id)
    .fetch_one(&repo.pool)
    .await
    .expect("落库行回读失败");
    assert_eq!(
        row.try_get::<String, _>("email").unwrap(),
        "visitor@example.test"
    );
    assert_eq!(
        row.try_get::<String, _>("url").unwrap(),
        "https://example.test/~visitor"
    );
    assert_eq!(row.try_get::<String, _>("ip").unwrap(), "203.0.113.9");
    assert_eq!(
        row.try_get::<String, _>("agent").unwrap(),
        "rust-test-agent/1.0"
    );

    let public = repo
        .comments_for_post(post.id, "asc", 50, 0)
        .await
        .expect("前台评论读取失败");
    let created = public
        .iter()
        .find(|c| c.id == comment_id)
        .expect("新评论应在前台列表");
    assert_eq!(created.author, "落库访客");
    assert_eq!(created.content, "采集字段落库留言");

    repo.delete_comment(comment_id).await.expect("清理删除失败");
}

#[tokio::test]
async fn author_reads_usermeta_for_display_fallback_chain() {
    let repo = sqlite_repo().await;

    let meta = repo
        .author_display_meta(1)
        .await
        .expect("作者元数据读取失败");
    assert_eq!(meta.get("nickname").map(String::as_str), Some("站点管理员"));
    assert_eq!(meta.get("first_name").map(String::as_str), Some("站点"));
    assert_eq!(meta.get("last_name").map(String::as_str), Some("管理员"));

    let by_id = repo.author(1).await.expect("作者按 ID 查询失败");
    assert_eq!(by_id.display_name, "站点管理员");

    let by_nicename = repo
        .author_by_nicename("admin")
        .await
        .expect("作者按 nicename 查询失败")
        .expect("admin 作者应存在");
    assert_eq!(by_nicename.display_name, "站点管理员");
}

#[tokio::test]
async fn delete_approved_comment_decrements_post_count() {
    let repo = sqlite_repo().await;
    let approved = repo
        .list_admin_comments(Some("1"), 10, 0)
        .await
        .expect("已审列表读取失败");
    let target = approved.first().expect("样例库应有一条已审评论");
    let post_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    let count_before = post_before.comment_count;

    repo.delete_comment(target.id)
        .await
        .expect("删除已审评论失败");

    let post_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(post_after.comment_count, count_before - 1);
    let missing = repo.comment_admin_by_id(target.id).await.expect("回读失败");
    assert!(missing.is_none(), "删除后不应再查到该评论");
}

#[tokio::test]
async fn delete_pending_comment_keeps_post_count() {
    let repo = sqlite_repo().await;
    let pending = repo
        .list_admin_comments(Some("0"), 10, 0)
        .await
        .expect("待审列表读取失败");
    let target = pending.first().expect("样例库应有一条待审评论");
    let post_before = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    let count_before = post_before.comment_count;

    repo.delete_comment(target.id)
        .await
        .expect("删除待审评论失败");

    let post_after = repo
        .get_post_by_id(target.post_id)
        .await
        .expect("文章回读失败")
        .expect("文章应存在");
    assert_eq!(
        post_after.comment_count, count_before,
        "删除待审评论不应改变文章计数"
    );
}

#[tokio::test]
async fn delete_missing_comment_returns_not_found() {
    let repo = sqlite_repo().await;
    let result = repo.delete_comment(999999).await;
    assert!(matches!(result, Err(RepoError::NotFound(_))));
}

#[tokio::test]
async fn attachment_can_be_created_and_listed_with_metadata() {
    let repo = sqlite_repo().await;
    let before = repo
        .list_attachments(None, 100, 0)
        .await
        .expect("媒体列表读取失败");
    assert_eq!(before.len(), 1, "样例库应只有 1 条附件记录");
    assert_eq!(before[0].id, 6);
    assert_eq!(before[0].file_path, "2026/01/cover-image.png");
    assert_eq!(before[0].alt, "示例封面图");

    let metadata_json = r#"{"file":"2026/12/upload-test.png","width":300,"height":200,"filesize":1234,"sizes":{"thumbnail":{"file":"upload-test-150x100.png","width":150,"height":100,"mime-type":"image/png"}}}"#;
    let new_id = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "测试上传".to_string(),
            slug: "upload-test".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/upload-test.png".to_string(),
            alt: "替代文本".to_string(),
            metadata_json: metadata_json.to_string(),
        })
        .await
        .expect("新增附件记录失败");
    assert!(new_id > 6);

    let after = repo
        .list_attachments(None, 100, 0)
        .await
        .expect("媒体列表读取失败");
    assert_eq!(after.len(), 2);
    let row = after
        .iter()
        .find(|row| row.id == new_id)
        .expect("应能列出新增附件");
    assert_eq!(row.title, "测试上传");
    assert_eq!(row.slug, "upload-test");
    assert_eq!(row.mime_type, "image/png");
    assert_eq!(row.file_path, "2026/12/upload-test.png");
    assert_eq!(row.alt, "替代文本");
    assert_eq!(row.metadata, metadata_json);
    assert!(!row.date.is_empty());

    let summary = repo
        .attachment_by_id(new_id)
        .await
        .expect("按 ID 查附件失败")
        .expect("新增附件应可按 ID 读取");
    assert_eq!(summary.file_path, "2026/12/upload-test.png");
    assert_eq!(summary.alt, "替代文本");
}

#[tokio::test]
async fn attachment_list_filter_matches_title_slug_and_file() {
    let repo = sqlite_repo().await;
    let created = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "封面样张".to_string(),
            slug: "cover-sample".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/cover-sample.png".to_string(),
            alt: "样张替代".to_string(),
            metadata_json: String::new(),
        })
        .await
        .expect("新增附件记录失败");

    let by_title = repo
        .list_attachments(Some("样张"), 100, 0)
        .await
        .expect("标题筛选失败");
    assert!(
        by_title.iter().any(|r| r.id == created),
        "标题关键词应命中新增附件"
    );

    let by_slug = repo
        .list_attachments(Some("cover-sample"), 100, 0)
        .await
        .expect("slug 筛选失败");
    assert!(
        by_slug.iter().any(|r| r.id == created),
        "slug 关键词应命中新增附件"
    );

    let by_file = repo
        .list_attachments(Some("cover-sample.png"), 100, 0)
        .await
        .expect("文件名筛选失败");
    assert!(
        by_file.iter().any(|r| r.id == created),
        "文件名关键词应命中新增附件"
    );

    let miss = repo
        .list_attachments(Some("不存在的关键词xyz"), 100, 0)
        .await
        .expect("筛选失败");
    assert!(
        !miss.iter().any(|r| r.id == created),
        "不匹配关键词不应返回新增附件"
    );
}

#[tokio::test]
async fn attachment_filter_treats_like_wildcards_as_literals() {
    let repo = sqlite_repo().await;
    let target = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "报价 50% 说明".to_string(),
            slug: "alpha_beta".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/a_b.png".to_string(),
            alt: "通配符对照".to_string(),
            metadata_json: String::new(),
        })
        .await
        .expect("新增对照附件失败");
    let decoy = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "普通对照附件".to_string(),
            slug: "alphaxbeta".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/c.png".to_string(),
            alt: "下划线通配符诱饵".to_string(),
            metadata_json: String::new(),
        })
        .await
        .expect("新增诱饵附件失败");

    // 下划线字面量：未转义时 `alpha_beta` 的 `_` 会匹配 `alphaxbeta`。
    let by_slug = repo
        .list_attachments(Some("alpha_beta"), 100, 0)
        .await
        .expect("slug 筛选失败");
    assert!(
        by_slug.iter().any(|r| r.id == target),
        "下划线关键词应命中目标附件"
    );
    assert!(
        !by_slug.iter().any(|r| r.id == decoy),
        "下划线不应被当通配符误命中诱饵"
    );

    // 百分号字面量：`50%` 不应退化为匹配任意内容。
    let by_title = repo
        .list_attachments(Some("50%"), 100, 0)
        .await
        .expect("标题筛选失败");
    assert!(
        by_title.iter().any(|r| r.id == target),
        "百分号关键词应命中目标附件"
    );
    assert!(
        !by_title.iter().any(|r| r.id == decoy),
        "百分号不应被当通配符误命中诱饵"
    );

    repo.delete_attachment(target).await.ok();
    repo.delete_attachment(decoy).await.ok();
}

#[tokio::test]
async fn attachment_delete_removes_record_and_meta_and_404s_missing() {
    let repo = sqlite_repo().await;
    let created = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "待删除附件".to_string(),
            slug: "to-delete".to_string(),
            mime_type: "image/jpeg".to_string(),
            parent_id: 0,
            file_path: "2026/12/to-delete.jpg".to_string(),
            alt: "删除前替代".to_string(),
            metadata_json: String::new(),
        })
        .await
        .expect("新增附件记录失败");

    repo.create_comment(
        &CommentWriteRequest {
            post_id: created,
            author: "附件评论作者".to_string(),
            content: "挂在附件下的待删评论".to_string(),
            email: None,
            url: None,
            comment_ip: None,
            agent: None,
            user_id: 0,
            parent_id: 0,
        },
        CommentVerdict::Approved,
    )
    .await
    .expect("新建附件评论失败");
    let before_comments = repo
        .comments_for_post(created, "asc", 50, 0)
        .await
        .expect("删除前读取评论失败");
    assert_eq!(before_comments.len(), 1, "删除前附件应挂一条评论");

    repo.delete_attachment(created).await.expect("删除附件失败");

    let after_comments = repo
        .comments_for_post(created, "asc", 50, 0)
        .await
        .expect("删除后读取评论失败");
    assert!(after_comments.is_empty(), "附件删除后其关联评论应一并清空");

    let list = repo
        .list_attachments(None, 100, 0)
        .await
        .expect("读取列表失败");
    assert!(
        !list.iter().any(|r| r.id == created),
        "删除后列表不应再含该附件"
    );
    assert!(
        repo.attachment_by_id(created)
            .await
            .expect("回读失败")
            .is_none(),
        "删除后按 ID 查询应为空"
    );

    let again = repo.delete_attachment(created).await;
    assert!(
        matches!(again, Err(RepoError::NotFound(_))),
        "重复删除已不存在附件应返回 NotFound"
    );
    assert!(
        matches!(
            repo.delete_attachment(i64::MAX).await,
            Err(RepoError::NotFound(_))
        ),
        "不存在的附件 ID 应返回 NotFound"
    );
}

#[tokio::test]
async fn attachment_delete_clears_foreign_thumbnail_reference() {
    let repo = sqlite_repo().await;
    let post = repo
        .upsert_post(&PostWriteRequest {
            title: "封面引用文章".to_string(),
            content: "正文".to_string(),
            excerpt: String::new(),
            slug: "thumb-ref-post".to_string(),
            status: "draft".to_string(),
            post_type: "post".to_string(),
            author_id: Some(1),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id: None,
            menu_order: None,
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        })
        .await
        .expect("封面引用文章新建失败");

    let attached = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "封面引用附件".to_string(),
            slug: "thumb-ref-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/thumb-ref-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await
        .expect("封面引用附件新建失败");

    repo.set_thumbnail(post, Some(attached))
        .await
        .expect("挂封面应成功");
    let before_count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id' AND meta_value = ?",
        postmeta = repo.postmeta,
    )))
    .bind(post)
    .bind(attached.to_string())
    .fetch_one(&repo.pool)
    .await
    .expect("删除前统计封面引用失败");
    assert_eq!(before_count, 1, "删除前文章应存一条指向该附件的封面引用");

    repo.delete_attachment(attached)
        .await
        .expect("删除附件失败");

    let after_count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {postmeta} WHERE post_id = ? AND meta_key = '_thumbnail_id' AND meta_value = ?",
        postmeta = repo.postmeta,
    )))
    .bind(post)
    .bind(attached.to_string())
    .fetch_one(&repo.pool)
    .await
    .expect("删除后统计封面引用失败");
    assert_eq!(
        after_count, 0,
        "附件删除后应清掉别处的 _thumbnail_id 引用，不能留下悬空 ID"
    );
    assert!(
        repo.get_post_by_id(post)
            .await
            .expect("删除后回读文章失败")
            .is_some(),
        "清封面引用不应级联删除文章"
    );
}

#[tokio::test]
async fn attachment_parent_must_exist_when_nonzero() {
    let repo = sqlite_repo().await;
    let post = repo
        .upsert_post(&PostWriteRequest {
            title: "归属挂载文章".to_string(),
            content: "正文".to_string(),
            excerpt: String::new(),
            slug: "reg-parent-post".to_string(),
            status: "draft".to_string(),
            post_type: "post".to_string(),
            author_id: Some(1),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id: None,
            menu_order: None,
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        })
        .await
        .expect("临时文章新建失败");

    let attached = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "归属附件".to_string(),
            slug: "parent-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: post,
            file_path: "2026/12/parent-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await
        .expect("挂归属附件应成功");
    let row = repo
        .attachment_by_id(attached)
        .await
        .expect("回读失败")
        .expect("附件应存在");
    assert_eq!(row.parent_id, post);

    let bad = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "非法归属附件".to_string(),
            slug: "bad-parent-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 999999,
            file_path: "2026/12/bad-parent-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await;
    assert!(
        matches!(bad, Err(RepoError::InvalidInput(_))),
        "归属文章不存在应返回 InvalidInput"
    );

    repo.delete_attachment(attached)
        .await
        .expect("清理附件失败");
    repo.delete_post_permanently(post)
        .await
        .expect("清理文章失败");
}

#[tokio::test]
async fn attachment_list_paginates_and_counts_with_filter() {
    let repo = sqlite_repo().await;
    let baseline = repo.count_attachments(None).await.expect("基线总数失败");

    let mut created = Vec::new();
    for idx in 1..=3 {
        let id = repo
            .create_attachment(&AttachmentWriteRequest {
                author_id: 1,
                title: format!("分页附件{idx}"),
                slug: format!("paging-att-{idx}"),
                mime_type: "image/png".to_string(),
                parent_id: 0,
                file_path: format!("2026/12/paging-att-{idx}.png"),
                alt: String::new(),
                metadata_json: String::new(),
            })
            .await
            .expect("分页附件新建失败");
        created.push(id);
    }

    let total = repo.count_attachments(None).await.expect("总数失败");
    assert_eq!(total, baseline + 3, "总数应等于基线加新增 3 条");

    let first = repo.list_attachments(None, 2, 0).await.expect("第一页失败");
    let second = repo.list_attachments(None, 2, 2).await.expect("第二页失败");
    let third = repo.list_attachments(None, 2, 4).await.expect("第三页失败");
    assert_eq!(first.len(), 2, "第一页每页 2 条");
    assert_eq!(second.len(), 2, "第二页每页 2 条");
    assert_eq!(third.len(), 0, "超出偏移应返回空");

    let filtered_total = repo
        .count_attachments(Some("分页附件"))
        .await
        .expect("筛选总数失败");
    assert_eq!(filtered_total, 3, "按标题筛选应命中新增 3 条");
    let filtered = repo
        .list_attachments(Some("分页附件"), 100, 0)
        .await
        .expect("筛选列表失败");
    assert_eq!(filtered.len(), 3, "筛选列表应返回 3 条");

    for id in created {
        repo.delete_attachment(id).await.expect("清理附件失败");
    }
}

#[tokio::test]
async fn attachment_update_rewrites_title_alt_and_parent() {
    let repo = sqlite_repo().await;
    let post = repo
        .upsert_post(&PostWriteRequest {
            title: "编辑归属文章".to_string(),
            content: "正文".to_string(),
            excerpt: String::new(),
            slug: "edit-parent-post".to_string(),
            status: "draft".to_string(),
            post_type: "post".to_string(),
            author_id: Some(1),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id: None,
            menu_order: None,
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        })
        .await
        .expect("临时文章新建失败");

    let id = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "原始标题".to_string(),
            slug: "edit-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/edit-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await
        .expect("附件新建失败");

    repo.update_attachment(
        id,
        &AttachmentUpdateRequest {
            title: "更新后标题".to_string(),
            alt: "更新后的替代文本".to_string(),
            parent_id: post,
        },
    )
    .await
    .expect("更新附件应成功");

    let row = repo
        .attachment_by_id(id)
        .await
        .expect("回读失败")
        .expect("附件应存在");
    assert_eq!(row.title, "更新后标题");
    assert_eq!(row.alt, "更新后的替代文本");
    assert_eq!(row.parent_id, post);

    // 归属改回无归属，替代文本清空。
    repo.update_attachment(
        id,
        &AttachmentUpdateRequest {
            title: "再改标题".to_string(),
            alt: String::new(),
            parent_id: 0,
        },
    )
    .await
    .expect("改回无归属应成功");
    let row = repo
        .attachment_by_id(id)
        .await
        .expect("回读失败")
        .expect("附件应存在");
    assert_eq!(row.title, "再改标题");
    assert_eq!(row.alt, String::new());
    assert_eq!(row.parent_id, 0);

    repo.delete_attachment(id).await.expect("清理附件失败");
    repo.delete_post_permanently(post)
        .await
        .expect("清理文章失败");
}

#[tokio::test]
async fn attachment_update_404s_missing() {
    let repo = sqlite_repo().await;
    let result = repo
        .update_attachment(
            999999,
            &AttachmentUpdateRequest {
                title: "不存在".to_string(),
                alt: String::new(),
                parent_id: 0,
            },
        )
        .await;
    assert!(
        matches!(result, Err(RepoError::NotFound(_))),
        "更新不存在附件应返回 NotFound"
    );
}

#[tokio::test]
async fn attachment_update_rejects_missing_parent() {
    let repo = sqlite_repo().await;
    let id = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "归属待改附件".to_string(),
            slug: "bad-update-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/bad-update-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await
        .expect("附件新建失败");

    let result = repo
        .update_attachment(
            id,
            &AttachmentUpdateRequest {
                title: "归属改到不存在文章".to_string(),
                alt: String::new(),
                parent_id: 999999,
            },
        )
        .await;
    assert!(
        matches!(result, Err(RepoError::InvalidInput(_))),
        "归属文章不存在应返回 InvalidInput"
    );

    repo.delete_attachment(id).await.expect("清理附件失败");
}

#[tokio::test]
async fn author_term_and_comment_readers_follow_contract() {
    let repo = sqlite_repo().await;

    let author = repo
        .author_by_nicename("admin")
        .await
        .expect("作者 nicename 查询失败")
        .expect("admin 作者应存在");
    let author_posts = repo
        .list_posts_by_author(author.id, 10, 0)
        .await
        .expect("作者归档读取失败");
    assert_eq!(author_posts.len(), 3);
    let author_total = repo
        .count_posts_by_author(author.id)
        .await
        .expect("作者文章计数失败");
    assert_eq!(author_total, 3);

    let category = repo
        .term_by_slug("category", "uncategorized")
        .await
        .expect("分类查询失败")
        .expect("默认分类应存在");
    let category_posts = repo
        .list_posts_by_term(category.id, 10, 0)
        .await
        .expect("分类归档读取失败");
    assert_eq!(category_posts.len(), 3);
    let category_total = repo
        .count_posts_by_term(category.id)
        .await
        .expect("分类文章计数失败");
    assert_eq!(category_total, 3);

    let tag = repo
        .term_by_slug("post_tag", "rust")
        .await
        .expect("标签查询失败")
        .expect("rust 标签应存在");
    let tag_posts = repo
        .list_posts_by_term(tag.id, 10, 0)
        .await
        .expect("标签归档读取失败");
    assert_eq!(tag_posts.len(), 2);
    let tag_total = repo
        .count_posts_by_term(tag.id)
        .await
        .expect("标签文章计数失败");
    assert_eq!(tag_total, 2);

    let search = repo
        .search_posts("WordPress", 10, 0)
        .await
        .expect("搜索读取失败");
    assert!(!search.is_empty());
}

#[tokio::test]
async fn distribution_excludes_public_view_filter_and_groups_by_type_status() {
    let repo = sqlite_repo().await;
    let distribution = repo.post_distribution().await.expect("数据分布读取失败");

    let by_bucket: std::collections::HashMap<String, i64> = distribution.into_iter().collect();
    assert_eq!(by_bucket.get("post:publish"), Some(&3));
    assert!(by_bucket.contains_key("post:draft"));
    assert!(by_bucket.contains_key("page:publish"));
}

#[tokio::test]
async fn admin_post_filters_support_type_and_status() {
    let repo = sqlite_repo().await;
    let all_posts = repo
        .list_admin_posts("post", None, 100, 0)
        .await
        .expect("后台文章列表读取失败");
    let drafts = repo
        .list_admin_posts("post", Some("draft"), 100, 0)
        .await
        .expect("草稿过滤读取失败");
    let pages = repo
        .list_admin_posts("page", None, 100, 0)
        .await
        .expect("后台页面列表读取失败");

    assert_eq!(all_posts.len(), 4);
    assert_eq!(drafts.len(), 1);
    assert_eq!(pages.len(), 1);

    let all_total = repo
        .count_admin_posts("post", None)
        .await
        .expect("后台文章总数读取失败");
    let draft_total = repo
        .count_admin_posts("post", Some("draft"))
        .await
        .expect("草稿总数读取失败");
    let page_total = repo
        .count_admin_posts("page", None)
        .await
        .expect("后台页面总数读取失败");
    assert_eq!(all_total, 4);
    assert_eq!(draft_total, 1);
    assert_eq!(page_total, 1);
}

#[tokio::test]
async fn admin_post_list_limit_offset_and_count_pagination() {
    let repo = sqlite_repo().await;
    let baseline = repo
        .count_admin_posts("post", None)
        .await
        .expect("基线总数读取失败");

    let mut ids = Vec::new();
    for i in 0..8 {
        let req = PostWriteRequest {
            title: format!("分页临时文章{i}"),
            content: "临时正文".to_string(),
            excerpt: String::new(),
            slug: format!("reg-paging-{i}"),
            status: "publish".to_string(),
            post_type: "post".to_string(),
            author_id: Some(1),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id: None,
            menu_order: None,
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        };
        ids.push(repo.upsert_post(&req).await.expect("临时文章新建失败"));
    }

    let total = repo
        .count_admin_posts("post", None)
        .await
        .expect("总数读取失败");
    assert_eq!(total, baseline + 8);

    let page1 = repo
        .list_admin_posts("post", None, 10, 0)
        .await
        .expect("第一页读取失败");
    let page2 = repo
        .list_admin_posts("post", None, 10, 10)
        .await
        .expect("第二页读取失败");
    assert_eq!(page1.len(), 10);
    assert_eq!(page2.len(), (baseline + 8 - 10) as usize);
    let ids1: std::collections::HashSet<i64> = page1.iter().map(|p| p.id).collect();
    assert!(
        page2.iter().all(|p| !ids1.contains(&p.id)),
        "两页条目不应重复"
    );

    // 状态过滤下的计数与列表条数一致。
    let draft_total = repo
        .count_admin_posts("post", Some("draft"))
        .await
        .expect("草稿总数读取失败");
    let drafts = repo
        .list_admin_posts("post", Some("draft"), 10, 0)
        .await
        .expect("草稿列表读取失败");
    assert_eq!(drafts.len() as i64, draft_total);

    // 清理：回收站后永久删除临时文章，计数回退基线。
    for id in ids {
        repo.trash_post(id).await.expect("移入回收站失败");
        repo.delete_post_permanently(id)
            .await
            .expect("永久删除失败");
    }
    let after = repo
        .count_admin_posts("post", None)
        .await
        .expect("清理后总数读取失败");
    assert_eq!(after, baseline);
}

#[tokio::test]
async fn admin_term_list_filters_taxonomy_and_writes_round_trip() {
    let repo = sqlite_repo().await;
    let categories = repo
        .list_admin_terms(Some("category"))
        .await
        .expect("后台分类列表读取失败");
    let tags = repo
        .list_admin_terms(Some("post_tag"))
        .await
        .expect("后台标签列表读取失败");

    assert!(categories.iter().all(|term| term.taxonomy == "category"));
    assert!(tags.iter().all(|term| term.taxonomy == "post_tag"));
    assert!(!categories.is_empty());
    assert!(!tags.is_empty());
}

#[tokio::test]
async fn term_write_reuses_match_deletes_and_counts_published_posts() {
    let repo = sqlite_repo().await;
    let before = repo
        .list_admin_terms(Some("post_tag"))
        .await
        .expect("后台标签列表读取失败");
    let initial = before.len();

    let req = TermWriteRequest {
        name: "回归临时标签".to_string(),
        slug: "reg-temp-tag".to_string(),
        taxonomy: "post_tag".to_string(),
        description: String::new(),
        parent_id: 0,
    };
    let id = repo.upsert_term(&req).await.expect("新建标签失败");
    let after_create = repo
        .list_admin_terms(Some("post_tag"))
        .await
        .expect("新建后列表读取失败");
    assert_eq!(after_create.len(), initial + 1);

    // 对齐 WP：同 taxonomy 下名称相同即复用，不重复插入。
    let dup = TermWriteRequest {
        name: "回归临时标签".to_string(),
        slug: "reg-other-slug".to_string(),
        ..req.clone()
    };
    let id_dup = repo.upsert_term(&dup).await.expect("重复标签写入失败");
    assert_eq!(id, id_dup);
    let after_dup = repo
        .list_admin_terms(Some("post_tag"))
        .await
        .expect("复用后列表读取失败");
    assert_eq!(after_dup.len(), initial + 1);

    // count 口径：种子 Rust 标签仅关联 2 篇已发布文章。
    let rust = after_dup
        .iter()
        .find(|t| t.name == "Rust")
        .expect("种子 Rust 标签存在");
    assert_eq!(rust.count, 2);

    // 删除后从列表与读取层移除。
    repo.delete_term(id).await.expect("删除标签失败");
    assert!(repo.get_term_by_id(id).await.expect("删除后读取").is_none());
    let after_delete = repo
        .list_admin_terms(Some("post_tag"))
        .await
        .expect("删除后列表读取失败");
    assert_eq!(after_delete.len(), initial);
}

#[tokio::test]
async fn default_category_cannot_be_deleted() {
    let repo = sqlite_repo().await;
    let options = repo.site_options().await.expect("读取站点设置失败");
    assert!(options.default_category > 0, "种子应设置默认分类");
    let default_term = repo
        .get_term_by_id(options.default_category)
        .await
        .expect("读取默认分类失败")
        .expect("默认分类应存在");
    assert_eq!(default_term.taxonomy, "category");

    let result = repo.delete_term(options.default_category).await;
    assert!(
        matches!(result, Err(RepoError::InvalidInput(_))),
        "删除默认分类应返回 InvalidInput"
    );
    assert!(
        repo.get_term_by_id(options.default_category)
            .await
            .expect("删除后回读失败")
            .is_some(),
        "默认分类在拒绝删除后应仍然存在"
    );
}

#[tokio::test]
async fn sticky_post_sorts_to_front_of_front_list() {
    let repo = sqlite_repo().await;
    let mk = |slug: &str, title: &str| PostWriteRequest {
        title: title.to_string(),
        content: "临时正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: "publish".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id_a = repo
        .upsert_post(&mk("reg-sticky-a", "置顶 A"))
        .await
        .expect("新建临时文章 A");
    let id_b = repo
        .upsert_post(&mk("reg-sticky-b", "普通 B"))
        .await
        .expect("新建临时文章 B");

    // 未置顶：默认日期 / ID 倒序，后建的 B 在 A 之前。
    let before = repo.list_posts(20, 0).await.expect("置顶前列表读取失败");
    let ia = before
        .iter()
        .position(|p| p.id == id_a)
        .expect("A 应在列表");
    let ib = before
        .iter()
        .position(|p| p.id == id_b)
        .expect("B 应在列表");
    assert!(ib <= ia, "置顶前 B 不应排在 A 之后");

    repo.set_sticky(id_a, true).await.expect("置顶 A 失败");
    assert_eq!(
        repo.sticky_post_ids().await.expect("读取置顶列表失败"),
        vec![id_a]
    );

    let after = repo.list_posts(20, 0).await.expect("置顶后列表读取失败");
    let ia2 = after.iter().position(|p| p.id == id_a).expect("A 应在列表");
    let ib2 = after.iter().position(|p| p.id == id_b).expect("B 应在列表");
    assert!(ia2 < ib2, "置顶后 A 应排在 B 之前");

    repo.set_sticky(id_a, false).await.expect("取消置顶失败");
    assert!(
        repo.sticky_post_ids()
            .await
            .expect("取消后读取置顶列表失败")
            .is_empty()
    );
    let after2 = repo.list_posts(20, 0).await.expect("取消后列表读取失败");
    let ia3 = after2
        .iter()
        .position(|p| p.id == id_a)
        .expect("A 应在列表");
    let ib3 = after2
        .iter()
        .position(|p| p.id == id_b)
        .expect("B 应在列表");
    assert!(ib3 <= ia3, "取消置顶后顺序应恢复日期 / ID 倒序");

    let missing = repo.set_sticky(999999, true).await;
    assert!(
        matches!(missing, Err(RepoError::NotFound(_))),
        "不存在文章置顶应返回 NotFound"
    );
}

#[tokio::test]
async fn revision_snapshots_persist_list_and_cascade_delete() {
    let repo = sqlite_repo().await;
    let mk = |title: &str, content: &str, slug: &str| PostWriteRequest {
        title: title.to_string(),
        content: content.to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: "publish".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id = repo
        .upsert_post(&mk("初版标题", "初版正文", "rev-a"))
        .await
        .expect("新建临时文章");

    // 第一次更新：快照保留覆盖前的初版。
    repo.update_post(id, &mk("第二版标题", "第二版正文", "rev-a"))
        .await
        .expect("第一次更新失败");
    let revs1 = repo.list_revisions(id).await.expect("读取修订列表失败");
    assert_eq!(revs1.len(), 1);
    assert_eq!(revs1[0].title, "初版标题");
    assert_eq!(revs1[0].content, "初版正文");
    assert_eq!(revs1[0].post_type, "revision");
    assert_eq!(revs1[0].parent_id, id);

    // 第二次更新：再留一版，累计两条修订。
    repo.update_post(id, &mk("第三版标题", "第三版正文", "rev-a"))
        .await
        .expect("第二次更新失败");
    let revs2 = repo.list_revisions(id).await.expect("读取修订列表失败");
    assert_eq!(revs2.len(), 2);

    // 修订不进入前台普通文章列表。
    let front = repo.list_posts(20, 0).await.expect("前台列表读取失败");
    assert!(front.iter().all(|p| p.post_type != "revision"));

    // 永久删除主文章，修订快照随主文章级联清理。
    repo.delete_post_permanently(id)
        .await
        .expect("永久删除失败");
    let revs3 = repo
        .list_revisions(id)
        .await
        .expect("删除后读取修订列表失败");
    assert!(revs3.is_empty());
}

#[tokio::test]
async fn restore_revision_copies_snapshot_back_and_keeps_pre_restore_snapshot() {
    let repo = sqlite_repo().await;
    let mk = |title: &str, content: &str, slug: &str| PostWriteRequest {
        title: title.to_string(),
        content: content.to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: "publish".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id = repo
        .upsert_post(&mk("初版标题", "初版正文", "rev-r"))
        .await
        .expect("新建临时文章");
    repo.update_post(id, &mk("第二版标题", "第二版正文", "rev-r"))
        .await
        .expect("第一次更新失败");
    repo.update_post(id, &mk("第三版标题", "第三版正文", "rev-r"))
        .await
        .expect("第二次更新失败");

    let revs = repo.list_revisions(id).await.expect("读取修订列表失败");
    assert_eq!(revs.len(), 2);
    let first_id = revs
        .iter()
        .find(|r| r.title == "初版标题")
        .expect("初版快照")
        .id;

    // 还原初版：主文章标题 / 正文 / 摘要 / slug 回到快照。
    repo.restore_revision(id, first_id).await.expect("回滚失败");
    let restored = repo
        .get_post_by_id(id)
        .await
        .expect("读取主文章失败")
        .expect("主文章存在");
    assert_eq!(restored.title, "初版标题");
    assert_eq!(restored.content, "初版正文");
    assert_eq!(restored.slug, "rev-r");

    // 还原前当前第三版已入历史快照，累计三条。
    let after = repo
        .list_revisions(id)
        .await
        .expect("回滚后读取修订列表失败");
    assert_eq!(after.len(), 3);

    // 跨文章快照归属校验：返回 InvalidInput。
    let other = repo
        .upsert_post(&mk("另一篇", "另一篇正文", "rev-r-2"))
        .await
        .expect("新建第二篇失败");
    let cross = repo.restore_revision(other, first_id).await;
    assert!(matches!(cross, Err(RepoError::InvalidInput(_))));

    // 不存在的快照：返回 NotFound。
    let missing = repo.restore_revision(id, 999_999).await;
    assert!(matches!(missing, Err(RepoError::NotFound(_))));

    repo.delete_post_permanently(id)
        .await
        .expect("删除主文章失败");
    repo.delete_post_permanently(other)
        .await
        .expect("删除第二篇失败");
}

#[tokio::test]
async fn settings_save_and_read_back_persists_minimal_config() {
    let repo = sqlite_repo().await;
    let original = repo.site_options().await.expect("原始设置读取失败");

    let request = SettingsWriteRequest {
        title: "回归测试站点".to_string(),
        tagline: "最小 WP 复刻".to_string(),
        home: "http://127.0.0.1:8080".to_string(),
        site_url: "http://127.0.0.1:8080".to_string(),
        posts_per_page: 5,
        permalink_structure: "/%postname%/".to_string(),
        category_base: "category".to_string(),
        tag_base: "tag".to_string(),
        timezone_string: "Asia/Shanghai".to_string(),
        gmt_offset: 8.0,
        date_format: "Y-m-d".to_string(),
        time_format: "H:i".to_string(),
        comments_per_page: 20,
        comment_order: "desc".to_string(),
        thread_comments: true,
        thread_comments_depth: 3,
        show_on_front: "posts".to_string(),
        page_on_front: 0,
        page_for_posts: 0,
        allowed_upload_mimes: String::new(),
        comment_moderation: true,
        comment_previously_approved: false,
        moderation_keys: "spam, casino".to_string(),
        comment_max_links: 2,
        disallowed_keys: "viagra, casino".to_string(),
        comments_notify: true,
        moderation_notify: false,
        show_avatars: true,
        avatar_default: "mp".to_string(),
        admin_email: "admin@example.test".to_string(),
        default_category: 2,
        page_for_privacy_policy: 3,
        blog_public: false,
        default_comment_status: "closed".to_string(),
        thumbnail_size_w: 120,
        thumbnail_size_h: 90,
        medium_size_w: 260,
        medium_size_h: 200,
        large_size_w: 900,
        large_size_h: 700,
    };

    repo.save_site_settings(&request)
        .await
        .expect("设置保存失败");
    let updated = repo.site_options().await.expect("回读设置失败");

    assert_eq!(updated.title, request.title);
    assert_eq!(updated.tagline, request.tagline);
    assert_eq!(updated.posts_per_page, 5);
    assert_eq!(updated.comments_per_page, 20);
    assert_eq!(updated.comment_order, "desc");
    assert_eq!(updated.thread_comments_depth, 3);
    assert_eq!(updated.timezone_string, request.timezone_string);
    assert_eq!(updated.date_format, request.date_format);
    assert!(updated.comment_moderation);
    assert!(!updated.comment_previously_approved);
    assert_eq!(updated.moderation_keys, "spam, casino");
    assert_eq!(updated.comment_max_links, 2);
    assert_eq!(updated.disallowed_keys, "viagra, casino");
    assert!(updated.comments_notify);
    assert!(!updated.moderation_notify);
    assert_eq!(updated.admin_email, "admin@example.test");
    assert_eq!(updated.default_category, 2);
    assert_eq!(updated.page_for_privacy_policy, 3);
    assert!(!updated.blog_public);
    assert_eq!(updated.default_comment_status, "closed");
    assert_eq!(updated.thumbnail_size_w, 120);
    assert_eq!(updated.thumbnail_size_h, 90);
    assert_eq!(updated.medium_size_w, 260);
    assert_eq!(updated.medium_size_h, 200);
    assert_eq!(updated.large_size_w, 900);
    assert_eq!(updated.large_size_h, 700);

    repo.save_site_settings(&original.into_write_request())
        .await
        .expect("恢复原始设置失败");
}

#[tokio::test]
async fn settings_options_normalize_invalid_enum_and_negative_sizes() {
    let repo = sqlite_repo().await;
    let original = repo.site_options().await.expect("原始设置读取失败");
    let mut request = original.clone().into_write_request();
    request.default_comment_status = "bogus".to_string();
    request.default_category = -5;
    request.page_for_privacy_policy = -3;
    request.thumbnail_size_w = -1;
    request.thumbnail_size_h = -2;
    request.medium_size_w = -3;
    request.medium_size_h = -4;
    request.large_size_w = -5;
    request.large_size_h = -6;

    repo.save_site_settings(&request)
        .await
        .expect("保存非法枚举与负值失败");
    let updated = repo.site_options().await.expect("回读设置失败");

    assert_eq!(updated.default_comment_status, "open");
    assert_eq!(updated.default_category, 0);
    assert_eq!(updated.page_for_privacy_policy, 0);
    assert_eq!(updated.thumbnail_size_w, 0);
    assert_eq!(updated.thumbnail_size_h, 0);
    assert_eq!(updated.medium_size_w, 0);
    assert_eq!(updated.medium_size_h, 0);
    assert_eq!(updated.large_size_w, 0);
    assert_eq!(updated.large_size_h, 0);

    repo.save_site_settings(&original.into_write_request())
        .await
        .expect("恢复原始设置失败");
}

#[tokio::test]
async fn allowed_upload_mimes_persist_normalized_and_default_when_empty() {
    let repo = sqlite_repo().await;
    let original = repo.site_options().await.expect("原始设置读取失败");

    // 自定义清单：混入大写、空白与重复扩展名，回读应规范化为小写逗号分隔去重。
    let mut request = original.clone().into_write_request();
    request.allowed_upload_mimes = "PDF, txt , TXT, DOCX  ".to_string();
    repo.save_site_settings(&request)
        .await
        .expect("自定义类型清单保存失败");
    let updated = repo.site_options().await.expect("回读设置失败");
    assert_eq!(updated.allowed_upload_mimes, "pdf,txt,docx");

    // 空清单回退内置默认全集。
    let mut empty_request = original.clone().into_write_request();
    empty_request.allowed_upload_mimes = String::new();
    repo.save_site_settings(&empty_request)
        .await
        .expect("空类型清单保存失败");
    let reset = repo.site_options().await.expect("回读设置失败");
    assert_eq!(
        reset.allowed_upload_mimes,
        crate::models::DEFAULT_ALLOWED_UPLOAD_MIMES
    );

    repo.save_site_settings(&original.into_write_request())
        .await
        .expect("恢复原始设置失败");
}

#[tokio::test]
async fn admin_password_hash_can_be_upgraded_after_login() {
    let repo = sqlite_repo().await;
    let before = repo
        .admin_credentials_by_login("admin")
        .await
        .expect("读取登录账号失败")
        .expect("admin 账号存在");
    assert_eq!(before.user_pass, "PLACEHOLDER_NOT_A_REAL_HASH");

    let upgraded = "$wp$2y$12$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q";
    repo.update_user_password_hash(before.id, upgraded)
        .await
        .expect("回写新哈希失败");

    let after = repo
        .admin_credentials_by_login("admin")
        .await
        .expect("回读登录账号失败")
        .expect("admin 账号存在");
    assert_eq!(after.id, before.id);
    assert_eq!(after.user_pass, upgraded);
}

#[tokio::test]
async fn capabilities_meta_seeded_for_admin_and_missing_for_unknown_user() {
    let repo = sqlite_repo().await;
    let admin = repo
        .admin_credentials_by_login("admin")
        .await
        .expect("读取登录账号失败")
        .expect("admin 账号存在");

    let meta = repo
        .user_capabilities_meta(admin.id)
        .await
        .expect("读取角色元键失败");
    let value = meta.expect("种子用户应带 capabilities 元键");
    assert!(value.contains("administrator"));

    let unknown = repo
        .user_capabilities_meta(999_999)
        .await
        .expect("未知用户不应报错");
    assert!(unknown.is_none());
}

#[tokio::test]
async fn post_can_be_trashed_and_deleted_permanently() {
    let repo = sqlite_repo().await;
    let before = repo
        .list_admin_posts("post", None, 100, 0)
        .await
        .expect("后台文章列表读取失败");
    let initial = before.len();

    let req = PostWriteRequest {
        title: "回收站临时文章".to_string(),
        content: "临时正文".to_string(),
        excerpt: String::new(),
        slug: "reg-trash-post".to_string(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id = repo.upsert_post(&req).await.expect("临时文章新建失败");

    repo.trash_post(id).await.expect("移入回收站失败");
    let trashed = repo
        .get_post_by_id(id)
        .await
        .expect("回收站文章回读失败")
        .expect("回收站文章应仍可按 ID 读取");
    assert_eq!(trashed.status, "trash");

    let trash_list = repo
        .list_admin_posts("post", Some("trash"), 100, 0)
        .await
        .expect("回收站列表读取失败");
    assert!(trash_list.iter().any(|p| p.id == id), "回收站应列出该文章");

    repo.restore_post(id).await.expect("回收站恢复失败");
    let restored = repo
        .get_post_by_id(id)
        .await
        .expect("恢复后回读失败")
        .expect("恢复后文章应仍可按 ID 读取");
    assert_eq!(restored.status, "publish", "恢复后状态应回退为 publish");

    // 非回收站文章不可再恢复；不存在文章返回 NotFound。
    assert!(
        matches!(repo.restore_post(id).await, Err(RepoError::InvalidInput(_))),
        "对非回收站文章恢复应返回 InvalidInput"
    );
    assert!(matches!(
        repo.restore_post(999_999).await,
        Err(RepoError::NotFound(_))
    ));

    repo.delete_post_permanently(id)
        .await
        .expect("永久删除失败");
    assert!(
        repo.get_post_by_id(id)
            .await
            .expect("删除后回读失败")
            .is_none(),
        "永久删除后不应再按 ID 读到"
    );
    let after = repo
        .list_admin_posts("post", None, 100, 0)
        .await
        .expect("删除后后台列表读取失败");
    assert_eq!(after.len(), initial, "永久删除后后台文章数量应回到基线");
    assert!(after.iter().all(|p| p.id != id));

    // 不存在的文章返回 404 口径。
    assert!(repo.trash_post(999_999).await.is_err());
    assert!(repo.delete_post_permanently(999_999).await.is_err());
}

#[tokio::test]
async fn post_format_round_trip_keeps_existing_term_and_clears_on_standard() {
    let repo = sqlite_repo().await;
    let base = |slug: &str, format: Option<&str>| PostWriteRequest {
        title: "格式样本文章".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: format.map(str::to_string),
    };

    // 新建即带格式：术语按 `post-format-quote` 建出，关系挂到文章上。
    let id = repo
        .upsert_post(&base("reg-format-post", Some("quote")))
        .await
        .expect("带格式的文章新建失败");
    assert_eq!(
        repo.post_format(id).await.expect("读取格式失败"),
        Some("quote".to_string())
    );
    let formats = repo.post_formats(&[id]).await.expect("批量读取格式失败");
    assert_eq!(formats.get(&id).map(String::as_str), Some("quote"));

    // `terms_for_post` 只回分类 / 标签：`post_format` 术语不能混进术语面板与 `term_ids`。
    let terms = repo.terms_for_post(id).await.expect("读取术语失败");
    assert!(
        terms.iter().all(|term| term.taxonomy != "post_format"),
        "post_format 术语不应出现在文章术语列表里"
    );

    // 未提交格式（`None`）时更新不清格式：关系按 taxonomy 保住。
    let mut update = base("reg-format-post", None);
    update.title = "格式样本文章（改标题）".to_string();
    repo.update_post(id, &update).await.expect("更新失败");
    assert_eq!(
        repo.post_format(id).await.expect("更新后读取格式失败"),
        Some("quote".to_string()),
        "只改标题不应丢掉既有格式"
    );

    // 未知 slug 按 `set_post_format()` 收敛为标准格式。
    repo.update_post(id, &base("reg-format-post", Some("podcast")))
        .await
        .expect("写入未知格式不应报错");
    assert_eq!(repo.post_format(id).await.expect("读取格式失败"), None);

    // 再设一次格式，然后用空串显式清空。
    repo.set_post_format(id, "gallery")
        .await
        .expect("直接设格式失败");
    assert_eq!(
        repo.post_format(id).await.expect("读取格式失败"),
        Some("gallery".to_string())
    );
    repo.set_post_format(id, "").await.expect("清除格式失败");
    assert_eq!(repo.post_format(id).await.expect("读取格式失败"), None);

    repo.delete_post_permanently(id)
        .await
        .expect("清理临时文章失败");
}

#[tokio::test]
async fn post_slug_gets_unique_suffix_on_conflict() {
    let repo = sqlite_repo().await;

    let make = |slug: &str| PostWriteRequest {
        title: "slug 冲突临时文章".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };

    let id_a = repo
        .upsert_post(&make("reg-slug-base"))
        .await
        .expect("A 新建失败");
    let id_b = repo
        .upsert_post(&make("reg-slug-base"))
        .await
        .expect("B 新建失败");
    let id_c = repo
        .upsert_post(&make("reg-slug-base"))
        .await
        .expect("C 新建失败");

    let slug_a = repo.get_post_by_id(id_a).await.unwrap().unwrap().slug;
    let slug_b = repo.get_post_by_id(id_b).await.unwrap().unwrap().slug;
    let slug_c = repo.get_post_by_id(id_c).await.unwrap().unwrap().slug;
    assert_eq!(slug_a, "reg-slug-base");
    assert_eq!(slug_b, "reg-slug-base-2");
    assert_eq!(slug_c, "reg-slug-base-3");

    // 更新 A 抢占 B 的 slug：排除自身后输入 slug 冲突，按 WP 口径继续追加编号。
    repo.update_post(id_a, &make("reg-slug-base-2"))
        .await
        .expect("A 更新失败");
    let slug_a_after = repo.get_post_by_id(id_a).await.unwrap().unwrap().slug;
    assert_eq!(slug_a_after, "reg-slug-base-2-2");

    // 空 slug 按标题生成：中文标题经百分号编码落库；纯标点标题清洗后为空，兜底为 post 开头。
    let chinese = PostWriteRequest {
        title: "纯中文标题".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: String::new(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id_chinese = repo.upsert_post(&chinese).await.expect("中文标题新建失败");
    let slug_chinese = repo.get_post_by_id(id_chinese).await.unwrap().unwrap().slug;
    assert!(!slug_chinese.is_empty());
    assert!(
        slug_chinese.starts_with('%'),
        "中文标题应编码为百分号 slug，实际 {slug_chinese}"
    );
    assert_eq!(
        slug_chinese,
        crate::util::sanitize_slug("纯中文标题"),
        "落库 slug 应与纯函数输出一致"
    );

    let punct = PostWriteRequest {
        title: "--- !@#$ ".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: String::new(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id_empty = repo.upsert_post(&punct).await.expect("纯标点标题新建失败");
    let slug_empty = repo.get_post_by_id(id_empty).await.unwrap().unwrap().slug;
    assert!(!slug_empty.is_empty());
    assert!(
        slug_empty.starts_with("post"),
        "清洗后为空应兜底为 post 系列，实际 {slug_empty}"
    );

    // 清理临时文章，避免污染共享 SQLite 样例库上的其他用例。
    for temp_id in [id_a, id_b, id_c, id_chinese, id_empty] {
        repo.delete_post_permanently(temp_id)
            .await
            .expect("临时文章清理失败");
    }
}

#[tokio::test]
async fn post_thumbnail_can_be_attached_replaced_unbound_and_rejected() {
    let repo = sqlite_repo().await;

    let make = |thumbnail_id: Option<i64>| PostWriteRequest {
        title: "封面临时文章".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: "reg-thumbnail-post".to_string(),
        status: "draft".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id,
        scheduled_at: None,
        password: None,
        format: None,
    };

    // 新建文章挂封面到样例附件 6。
    let id = repo
        .upsert_post(&make(Some(6)))
        .await
        .expect("挂封面新建失败");
    let thumb = repo.thumbnail_for_post(id).await.expect("封面读取失败");
    assert_eq!(thumb.expect("应挂有封面").id, 6);

    // 新增一个附件，更新文章把封面换到新附件。
    let new_attachment = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: "封面替代附件".to_string(),
            slug: "thumbnail-alt".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/thumbnail-alt.png".to_string(),
            alt: "替代封面".to_string(),
            metadata_json: "{}".to_string(),
        })
        .await
        .expect("新增附件失败");
    repo.update_post(id, &make(Some(new_attachment)))
        .await
        .expect("换封面更新失败");
    let thumb = repo.thumbnail_for_post(id).await.expect("换封面后读取失败");
    assert_eq!(thumb.expect("换封面后应仍有封面").id, new_attachment);

    // None 表示未提交该字段：更新后既有封面保留不变。
    repo.update_post(id, &make(None))
        .await
        .expect("保留封面更新失败");
    let thumb = repo.thumbnail_for_post(id).await.expect("保留封面读取失败");
    assert_eq!(thumb.expect("未提交封面应保留既有封面").id, new_attachment);

    // Some(0) 表示解绑封面。
    repo.update_post(id, &make(Some(0)))
        .await
        .expect("解绑封面失败");
    let thumb = repo.thumbnail_for_post(id).await.expect("解绑后读取失败");
    assert!(thumb.is_none(), "解绑后应无封面");

    // 不存在的附件 ID 应被判为无效输入。
    let bad = make(Some(999_999));
    assert!(
        repo.update_post(id, &bad).await.is_err(),
        "非法附件 ID 应报错"
    );

    // 清理临时文章，避免污染临时库上的其他断言。
    repo.delete_post_permanently(id)
        .await
        .expect("临时文章清理失败");
}

trait SettingsWriteTestExt {
    fn into_write_request(self) -> SettingsWriteRequest;
}

impl SettingsWriteTestExt for SiteOptions {
    fn into_write_request(self) -> SettingsWriteRequest {
        SettingsWriteRequest {
            title: self.title,
            tagline: self.tagline,
            home: self.home,
            site_url: self.site_url,
            posts_per_page: self.posts_per_page,
            permalink_structure: self.permalink_structure,
            category_base: self.category_base,
            tag_base: self.tag_base,
            timezone_string: self.timezone_string,
            gmt_offset: self.gmt_offset,
            date_format: self.date_format,
            time_format: self.time_format,
            comments_per_page: self.comments_per_page,
            comment_order: self.comment_order,
            thread_comments: self.thread_comments,
            thread_comments_depth: self.thread_comments_depth,
            show_on_front: self.show_on_front,
            page_on_front: self.page_on_front,
            page_for_posts: self.page_for_posts,
            allowed_upload_mimes: self.allowed_upload_mimes,
            comment_moderation: self.comment_moderation,
            comment_previously_approved: self.comment_previously_approved,
            moderation_keys: self.moderation_keys,
            comment_max_links: self.comment_max_links,
            disallowed_keys: self.disallowed_keys,
            comments_notify: self.comments_notify,
            moderation_notify: self.moderation_notify,
            show_avatars: self.show_avatars,
            avatar_default: self.avatar_default,
            admin_email: self.admin_email,
            default_category: self.default_category,
            page_for_privacy_policy: self.page_for_privacy_policy,
            blog_public: self.blog_public,
            default_comment_status: self.default_comment_status,
            thumbnail_size_w: self.thumbnail_size_w,
            thumbnail_size_h: self.thumbnail_size_h,
            medium_size_w: self.medium_size_w,
            medium_size_h: self.medium_size_h,
            large_size_w: self.large_size_w,
            large_size_h: self.large_size_h,
        }
    }
}

#[tokio::test]
async fn search_keyword_with_injection_vector_is_treated_as_literal() {
    let repo = sqlite_repo().await;
    let title_vector = "injection' OR '1'='1";
    let content_vector = "<script>alert(1)</script>";

    let req = PostWriteRequest {
        title: title_vector.to_string(),
        content: content_vector.to_string(),
        excerpt: String::new(),
        slug: "injection-vector".to_string(),
        status: "publish".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let id = repo
        .upsert_post(&req)
        .await
        .expect("含注入向量的文章应能正常落库，不被 SQL 语法破坏");

    let results = repo
        .search_posts(title_vector, 100, 0)
        .await
        .expect("注入向量作为搜索关键词不应报错");
    assert!(
        results.iter().any(|p| p.id == id),
        "整体向量作为字面量应命中新建文章"
    );

    // 未被 `; DROP` / 注释类向量破坏：基线已发布文章仍在，总数 = 基线 3 + 新建 1。
    let total = repo.count_published_posts().await.expect("发布计数失败");
    assert_eq!(total, 4, "注入向量不应删除或篡改既有文章");

    let missing = repo
        .search_posts("bogus-no-match-zzz", 100, 0)
        .await
        .expect("不匹配关键词搜索失败");
    assert!(missing.is_empty(), "不匹配向量不应返回任何文章");

    repo.delete_post_permanently(id)
        .await
        .expect("临时文章清理失败");
}

#[tokio::test]
async fn attachment_filter_with_injection_vector_is_treated_as_literal() {
    let repo = sqlite_repo().await;
    let title_vector = "<script>alert(1)</script>";

    let created = repo
        .create_attachment(&AttachmentWriteRequest {
            author_id: 1,
            title: title_vector.to_string(),
            slug: "inject-att".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: "2026/12/inject-att.png".to_string(),
            alt: String::new(),
            metadata_json: String::new(),
        })
        .await
        .expect("含注入向量的附件应能正常落库");

    let by_vector = repo
        .list_attachments(Some(title_vector), 100, 0)
        .await
        .expect("注入向量作为筛选关键词不应报错");
    assert!(
        by_vector.iter().any(|r| r.id == created),
        "整体向量作为字面量应命中新建附件"
    );

    let missing = repo
        .list_attachments(Some("bogus-no-match-zzz"), 100, 0)
        .await
        .expect("不匹配关键词筛选失败");
    assert!(
        !missing.iter().any(|r| r.id == created),
        "不匹配向量不应返回新建附件"
    );
}

#[tokio::test]
async fn admin_user_list_create_update_round_trips() {
    let repo = sqlite_repo().await;

    let before = repo.list_admin_users().await.expect("用户列表读取失败");
    assert_eq!(before.len(), 1, "种子库仅 admin 一个用户");
    assert_eq!(before[0].roles, vec!["administrator".to_string()]);

    let created = repo
        .create_admin_user(&NewAdminUser {
            user_login: "editor_one".into(),
            user_email: "editor@example.test".into(),
            display_name: "编辑一号".into(),
            password_hash: "$P$dummyhash".to_string(),
            roles: vec!["editor".to_string()],
        })
        .await
        .expect("新建用户失败");

    assert!(
        repo.admin_user_login_taken("editor_one")
            .await
            .expect("查重失败")
    );

    let dup = repo
        .create_admin_user(&NewAdminUser {
            user_login: "editor_one".into(),
            user_email: "x@example.test".into(),
            display_name: "重复".into(),
            password_hash: "$P$dummy".into(),
            roles: vec!["subscriber".into()],
        })
        .await;
    assert!(
        matches!(dup, Err(RepoError::Conflict(_))),
        "重复登录名应返回 Conflict"
    );

    let dup_email = repo
        .create_admin_user(&NewAdminUser {
            user_login: "another_one".into(),
            user_email: "editor@example.test".into(),
            display_name: "邮箱重复".into(),
            password_hash: "$P$dummy".into(),
            roles: vec!["subscriber".into()],
        })
        .await;
    assert!(
        matches!(dup_email, Err(RepoError::Conflict(_))),
        "重复邮箱应返回 Conflict"
    );

    let after = repo.list_admin_users().await.expect("新建后列表读取失败");
    assert_eq!(after.len(), 2);
    let new_user = after
        .iter()
        .find(|u| u.id == created)
        .expect("新用户应在列表");
    assert_eq!(new_user.roles, vec!["editor".to_string()]);
    assert_eq!(new_user.user_email, "editor@example.test");
    // 列表视图不含密码哈希字段（结构层保证）；调试串中也不应出现落库哈希。
    assert!(!format!("{new_user:?}").contains("$P$dummyhash"));

    let updated = repo
        .update_admin_user(
            created,
            &AdminUserUpdate {
                display_name: "编辑一号改".into(),
                user_email: "editor2@example.test".into(),
                roles: Some(vec!["author".to_string()]),
                password_hash: None,
                nickname: "昵称改".into(),
                first_name: "名".into(),
                last_name: "姓".into(),
                description: "简介改".into(),
            },
        )
        .await
        .expect("更新用户失败");
    assert!(updated, "存在用户应更新成功");

    let updated_list = repo.list_admin_users().await.expect("更新后列表读取失败");
    let changed = updated_list
        .iter()
        .find(|u| u.id == created)
        .expect("更新后仍存在");
    assert_eq!(changed.display_name, "编辑一号改");
    assert_eq!(changed.roles, vec!["author".to_string()]);
    assert_eq!(changed.nickname, "昵称改");
    assert_eq!(changed.first_name, "名");
    assert_eq!(changed.last_name, "姓");
    assert_eq!(changed.description, "简介改");

    let missing = repo
        .update_admin_user(
            999_999,
            &AdminUserUpdate {
                display_name: "x".into(),
                user_email: "x@x.test".into(),
                roles: None,
                password_hash: None,
                nickname: String::new(),
                first_name: String::new(),
                last_name: String::new(),
                description: String::new(),
            },
        )
        .await
        .expect("未知用户更新不应报错");
    assert!(!missing, "未知用户应返回 Ok(false)");
}

#[tokio::test]
async fn reset_user_lookup_and_token_round_trip() {
    let repo = sqlite_repo().await;

    let user_id = repo
        .create_admin_user(&NewAdminUser {
            user_login: "reset_user".into(),
            user_email: "reset@example.test".into(),
            display_name: "找回用户".into(),
            password_hash: "$P$dummy".into(),
            roles: vec!["subscriber".into()],
        })
        .await
        .expect("新建找回用户失败");

    // 按登录名与邮箱均能命中同一用户；未命中返回 None。
    let by_login = repo
        .find_reset_user("reset_user")
        .await
        .expect("按登录名查找失败")
        .expect("登录名应命中");
    assert_eq!(by_login.id, user_id);
    let by_email = repo
        .find_reset_user("reset@example.test")
        .await
        .expect("按邮箱查找失败")
        .expect("邮箱应命中");
    assert_eq!(by_email.id, user_id);
    assert!(
        repo.find_reset_user("nobody@example.test")
            .await
            .expect("未命中查找不应报错")
            .is_none()
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let token = "reset-token-001";
    repo.create_reset_token(user_id, token, now + 3600)
        .await
        .expect("落库令牌失败");

    let stored = repo
        .take_reset_token(token)
        .await
        .expect("读取令牌失败")
        .expect("令牌应存在");
    assert_eq!(stored.user_id, user_id);
    assert!(stored.expires_at > now, "令牌应在有效期内");

    // 一次性令牌：作废后再次读取应为 None。
    repo.consume_reset_token(token).await.expect("作废令牌失败");
    assert!(
        repo.take_reset_token(token)
            .await
            .expect("作废后读取不应报错")
            .is_none()
    );

    // 同用户重发令牌：旧令牌被顶替，只保留最新一条。
    let token_a = "reset-token-A";
    let token_b = "reset-token-B";
    repo.create_reset_token(user_id, token_a, now + 3600)
        .await
        .expect("落令牌 A 失败");
    repo.create_reset_token(user_id, token_b, now + 3600)
        .await
        .expect("落令牌 B 失败");
    assert!(
        repo.take_reset_token(token_a)
            .await
            .expect("读取 A 失败")
            .is_none()
    );
    assert!(
        repo.take_reset_token(token_b)
            .await
            .expect("读取 B 失败")
            .is_some()
    );
}

#[tokio::test]
async fn batch_author_terms_thumbnail_match_single_row_methods() {
    let repo = sqlite_repo().await;
    let posts = repo.list_posts(10, 0).await.expect("文章列表读取失败");
    assert!(!posts.is_empty(), "样例库应有已发布文章");

    let post_ids: Vec<i64> = posts.iter().map(|p| p.id).collect();
    let author_ids: Vec<i64> = posts.iter().map(|p| p.author_id).collect();

    let authors = repo
        .authors_by_ids(&author_ids)
        .await
        .expect("批量作者读取失败");
    let terms_map = repo
        .terms_for_posts(&post_ids)
        .await
        .expect("批量术语读取失败");
    let thumbs = repo
        .thumbnails_for_posts(&post_ids)
        .await
        .expect("批量封面读取失败");

    for post in &posts {
        let single_author = repo.author(post.author_id).await.expect("单行作者读取失败");
        let batch_author = authors.get(&post.author_id).expect("批量作者应覆盖该作者");
        assert_eq!(batch_author.id, single_author.id);
        assert_eq!(batch_author.display_name, single_author.display_name);

        let single_terms = repo
            .terms_for_post(post.id)
            .await
            .expect("单行术语读取失败");
        let batch_terms = terms_map.get(&post.id).cloned().unwrap_or_default();
        assert_eq!(batch_terms.len(), single_terms.len());
        for (batch_term, single_term) in batch_terms.iter().zip(single_terms.iter()) {
            assert_eq!(batch_term.id, single_term.id);
            assert_eq!(batch_term.name, single_term.name);
            assert_eq!(batch_term.taxonomy, single_term.taxonomy);
        }

        let single_thumb = repo
            .thumbnail_for_post(post.id)
            .await
            .expect("单行封面读取失败");
        let batch_thumb = thumbs.get(&post.id).cloned().unwrap_or(None);
        assert_eq!(
            batch_thumb.as_ref().map(|t| t.id),
            single_thumb.as_ref().map(|t| t.id)
        );
    }

    // 空集合应返回空映射，不生成 `IN ()` 非法 SQL。
    assert!(
        repo.authors_by_ids(&[])
            .await
            .expect("空作者集合")
            .is_empty()
    );
    assert!(
        repo.terms_for_posts(&[])
            .await
            .expect("空术语集合")
            .is_empty()
    );
    assert!(
        repo.thumbnails_for_posts(&[])
            .await
            .expect("空封面集合")
            .is_empty()
    );

    // 缺失作者按「未命名作者」回退，口径同单行 author。
    let fallback = repo
        .authors_by_ids(&[999_999])
        .await
        .expect("缺失作者批量读取失败");
    let missing = fallback.get(&999_999).expect("应包含缺失作者回退");
    assert_eq!(missing.display_name, "未命名作者");
}

#[tokio::test]
async fn publish_due_future_posts_converts_only_due_posts() {
    let repo = sqlite_repo().await;

    let make = |slug: &str, status: &str, post_type: &str| PostWriteRequest {
        title: format!("定时 {slug}"),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: status.to_string(),
        post_type: post_type.to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: Vec::new(),
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };

    let due_id = repo
        .upsert_post(&make("due-later", "future", "post"))
        .await
        .expect("写入到期文章失败");
    let later_id = repo
        .upsert_post(&make("later-on", "future", "post"))
        .await
        .expect("写入未到期文章失败");
    let page_id = repo
        .upsert_post(&make("due-page", "future", "page"))
        .await
        .expect("写入定时页面失败");

    // 写入时 post_date 自动取当前时刻，这里直接改库造「已到期 / 未到期 / 页面」三种样本。
    let samples = [
        (due_id, "2020-01-01 00:00:00"),
        (later_id, "2999-12-31 23:59:59"),
        (page_id, "2020-01-01 00:00:00"),
    ];
    for (id, date) in samples {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_date = ?, post_date_gmt = ? WHERE ID = ?",
            posts = repo.posts,
        )))
        .bind(date)
        .bind(date)
        .bind(id)
        .execute(&repo.pool)
        .await
        .expect("改定时时刻失败");
    }

    let converted = repo
        .publish_due_future_posts("2027-01-01 00:00:00")
        .await
        .expect("到点发布失败");
    assert_eq!(converted, 1, "只应转换到期的文章");

    let due = repo
        .get_post_by_id(due_id)
        .await
        .expect("到期文章回读失败")
        .expect("到期文章应存在");
    assert_eq!(due.status, "publish", "到点后应转为已发布");
    assert_eq!(due.date, "2020-01-01 00:00:00", "定时时刻应保留原值");

    let later = repo
        .get_post_by_id(later_id)
        .await
        .expect("未到期文章回读失败")
        .expect("未到期文章应存在");
    assert_eq!(later.status, "future", "未到点应保持定时状态");

    let page = repo
        .get_post_by_id(page_id)
        .await
        .expect("定时页面回读失败")
        .expect("定时页面应存在");
    assert_eq!(page.status, "future", "页面不参与自动发布");

    let again = repo
        .publish_due_future_posts("2027-01-01 00:00:00")
        .await
        .expect("二次到点发布失败");
    assert_eq!(again, 0, "同一时刻重复触发不应再转换");
}

#[tokio::test]
async fn scheduled_status_converts_local_input_to_utc_post_date() {
    let repo = sqlite_repo().await;
    let offset_minutes = crate::site_time::offset_minutes(
        repo.site_options()
            .await
            .expect("读取站点设置失败")
            .gmt_offset,
    );

    let make = |slug: &str, status: &str, scheduled: Option<&str>| PostWriteRequest {
        title: format!("排期 {slug}"),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: status.to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: Vec::new(),
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: scheduled.map(str::to_string),
        password: None,
        format: None,
    };

    // 未来时刻：状态保持 future，post_date 存换算后的 UTC。
    let future_id = repo
        .upsert_post(&make("sch-future", "future", Some("2999-12-31 09:30")))
        .await
        .expect("写入定时文章失败");
    let expected_future = crate::site_time::local_to_utc("2999-12-31 09:30", offset_minutes)
        .expect("本地时间换算失败");
    let future = repo
        .get_post_by_id(future_id)
        .await
        .expect("定时文章回读失败")
        .expect("定时文章应存在");
    assert_eq!(future.status, "future", "未来时刻应保持定时状态");
    assert_eq!(
        future.date, expected_future,
        "post_date 应存换算后的 UTC 时刻"
    );

    // 已过去的时刻：直接落为 publish，发布日期仍保留用户填写值。
    let past_id = repo
        .upsert_post(&make("sch-past", "future", Some("2020-01-01 09:30")))
        .await
        .expect("写入过期排期失败");
    let expected_past =
        crate::site_time::local_to_utc("2020-01-01 09:30", offset_minutes).expect("换算失败");
    let past = repo
        .get_post_by_id(past_id)
        .await
        .expect("过期排期回读失败")
        .expect("过期排期应存在");
    assert_eq!(past.status, "publish", "已过去的时刻应直接发布");
    assert_eq!(past.date, expected_past, "发布日期应保留填写值");

    // 未填时刻：保持既有口径（post_date 取当前时刻、状态随入参）。
    let bare_id = repo
        .upsert_post(&make("sch-bare", "future", None))
        .await
        .expect("写入无时刻定时文章失败");
    let bare = repo
        .get_post_by_id(bare_id)
        .await
        .expect("无时刻文章回读失败")
        .expect("无时刻文章应存在");
    assert_eq!(bare.status, "future", "缺省时刻时保持入参状态");

    // 无法解析的时刻：拒绝写入。
    let bad = repo
        .upsert_post(&make("sch-bad", "future", Some("明天九点")))
        .await;
    assert!(
        matches!(bad, Err(RepoError::InvalidInput(_))),
        "无法解析的发布日期应报 InvalidInput，实际 {bad:?}"
    );

    for id in [future_id, past_id, bare_id] {
        repo.delete_post_permanently(id)
            .await
            .expect("清理排期样本失败");
    }
}

#[tokio::test]
async fn update_post_reschedules_future_and_publishes_when_due() {
    let repo = sqlite_repo().await;
    let offset_minutes = crate::site_time::offset_minutes(
        repo.site_options()
            .await
            .expect("读取站点设置失败")
            .gmt_offset,
    );

    let make = |scheduled: Option<&str>| PostWriteRequest {
        title: "重排期样本".to_string(),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: "sch-reschedule".to_string(),
        status: "future".to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: Vec::new(),
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: scheduled.map(str::to_string),
        password: None,
        format: None,
    };

    let id = repo
        .upsert_post(&make(Some("2999-01-02 09:00")))
        .await
        .expect("写入定时文章失败");
    let first = repo
        .get_post_by_id(id)
        .await
        .expect("回读失败")
        .expect("文章应存在");
    assert_eq!(first.status, "future");

    // 未提交时刻的更新：沿用原定时时刻，不重排。
    repo.update_post(id, &make(None)).await.expect("更新失败");
    let kept = repo
        .get_post_by_id(id)
        .await
        .expect("回读失败")
        .expect("文章应存在");
    assert_eq!(kept.status, "future", "未提交时刻应保持定时");
    assert_eq!(kept.date, first.date, "未提交时刻不应改动发布日期");

    // 提交更晚的时刻：重排期。
    repo.update_post(id, &make(Some("2999-06-06 18:45")))
        .await
        .expect("重排期失败");
    let rescheduled = repo
        .get_post_by_id(id)
        .await
        .expect("回读失败")
        .expect("文章应存在");
    assert_eq!(
        rescheduled.date,
        crate::site_time::local_to_utc("2999-06-06 18:45", offset_minutes).expect("换算失败"),
        "提交新时刻后应改写发布日期"
    );

    // 提交已过去的时刻：直接发布。
    repo.update_post(id, &make(Some("2020-02-02 08:00")))
        .await
        .expect("改到过期时刻失败");
    let published = repo
        .get_post_by_id(id)
        .await
        .expect("回读失败")
        .expect("文章应存在");
    assert_eq!(published.status, "publish", "过期时刻应直接发布");

    repo.delete_post_permanently(id)
        .await
        .expect("清理重排期样本失败");
}

#[test]
fn admin_post_filter_clause_covers_all_conditions() {
    let filter = AdminPostFilter {
        post_type: "post".to_string(),
        status: Some("draft".to_string()),
        keyword: Some("关键词".to_string()),
        author_id: Some(7),
        term_id: Some(3),
        after_date: Some("2027-01-01".to_string()),
        before_date: Some("2027-01-31".to_string()),
    };
    let (clause, params) = admin_post_filter_clause("wp_posts", "wp_term_relationships", &filter);

    assert!(clause.starts_with("WHERE post_type = ?"));
    assert!(clause.contains("AND post_status = ?"));
    assert!(clause.contains("post_title LIKE ? ESCAPE '!'"));
    assert!(clause.contains("EXISTS (SELECT 1 FROM wp_term_relationships tr"));
    assert!(clause.contains("tr.object_id = wp_posts.ID"));
    assert!(clause.contains("AND post_date >= ?"));
    assert!(clause.contains("AND post_date <= ?"));

    assert_eq!(
        params,
        vec![
            AdminFilterParam::Text("post".to_string()),
            AdminFilterParam::Text("draft".to_string()),
            AdminFilterParam::Text("%关键词%".to_string()),
            AdminFilterParam::Text("%关键词%".to_string()),
            AdminFilterParam::Int(7),
            AdminFilterParam::Int(3),
            AdminFilterParam::Text("2027-01-01".to_string()),
            AdminFilterParam::Text("2027-01-31".to_string()),
        ],
        "绑定参数顺序必须与子句占位符顺序一致"
    );
}

#[test]
fn admin_post_filter_normalized_drops_blank_and_all_values() {
    let filter = AdminPostFilter {
        post_type: "post".to_string(),
        status: Some(" all ".to_string()),
        keyword: Some("   ".to_string()),
        author_id: None,
        term_id: None,
        after_date: Some(String::new()),
        before_date: None,
    };
    let normalized = filter.normalized();
    assert_eq!(normalized.status, None, "all 应视为不过滤");
    assert_eq!(normalized.keyword, None, "空白关键词应被丢掉");
    assert_eq!(normalized.after_date, None, "空日期应被丢掉");
    assert!(!normalized.has_extra_conditions());

    let with_keyword = AdminPostFilter {
        post_type: "post".to_string(),
        keyword: Some(" 命中 ".to_string()),
        ..Default::default()
    }
    .normalized();
    assert_eq!(with_keyword.keyword.as_deref(), Some("命中"));
    assert!(with_keyword.has_extra_conditions());
}

#[tokio::test]
async fn admin_post_filter_narrows_list_and_count_consistently() {
    let repo = sqlite_repo().await;

    let make = |slug: &str, title: &str, status: &str, terms: Vec<i64>| PostWriteRequest {
        title: title.to_string(),
        content: format!("正文 {slug}"),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: status.to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms,
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };
    let category_id = repo
        .list_admin_terms(Some("category"))
        .await
        .expect("分类读取失败")
        .first()
        .map(|term| term.id)
        .unwrap_or(0);
    let marked = repo
        .upsert_post(&make(
            "filter-mark-a",
            "筛选标记甲",
            "draft",
            vec![category_id],
        ))
        .await
        .expect("新建筛选样本失败");
    let plain = repo
        .upsert_post(&make("filter-mark-b", "普通样本乙", "publish", vec![]))
        .await
        .expect("新建对照样本失败");

    let base = AdminPostFilter {
        post_type: "post".to_string(),
        ..Default::default()
    };

    let keyword = AdminPostFilter {
        keyword: Some("筛选标记甲".to_string()),
        ..base.clone()
    }
    .normalized();
    let rows = repo
        .list_admin_posts_filtered(&keyword, 10, 0)
        .await
        .expect("关键词筛选读取失败");
    let total = repo
        .count_admin_posts_filtered(&keyword)
        .await
        .expect("关键词筛选计数失败");
    assert_eq!(rows.len() as i64, total, "筛选后列表条数应与计数一致");
    assert!(
        rows.iter().any(|post| post.id == marked),
        "关键词应命中样本"
    );
    assert!(
        !rows.iter().any(|post| post.id == plain),
        "关键词不应命中对照样本"
    );

    let draft = AdminPostFilter {
        status: Some("draft".to_string()),
        ..base.clone()
    }
    .normalized();
    let rows = repo
        .list_admin_posts_filtered(&draft, 50, 0)
        .await
        .expect("状态筛选读取失败");
    assert!(rows.iter().all(|post| post.status == "draft"));
    assert!(rows.iter().any(|post| post.id == marked));

    let nobody = AdminPostFilter {
        author_id: Some(999_999),
        ..base.clone()
    }
    .normalized();
    let rows = repo
        .list_admin_posts_filtered(&nobody, 50, 0)
        .await
        .expect("作者筛选读取失败");
    assert!(rows.is_empty(), "不存在的作者不应命中任何文章");

    if category_id > 0 {
        let by_term = AdminPostFilter {
            term_id: Some(category_id),
            ..base.clone()
        }
        .normalized();
        let rows = repo
            .list_admin_posts_filtered(&by_term, 50, 0)
            .await
            .expect("分类筛选读取失败");
        let total = repo
            .count_admin_posts_filtered(&by_term)
            .await
            .expect("分类筛选计数失败");
        assert_eq!(rows.len() as i64, total);
        assert!(rows.iter().any(|post| post.id == marked));
    }

    let future = AdminPostFilter {
        after_date: Some("2999-01-01".to_string()),
        ..base.clone()
    }
    .normalized();
    let rows = repo
        .list_admin_posts_filtered(&future, 50, 0)
        .await
        .expect("日期筛选读取失败");
    assert!(rows.is_empty(), "未来下界不应命中");

    repo.delete_post_permanently(marked)
        .await
        .expect("清理筛选样本失败");
    repo.delete_post_permanently(plain)
        .await
        .expect("清理对照样本失败");
}
#[test]
fn admin_user_filter_clause_covers_keyword_and_role() {
    let filter = AdminUserFilter {
        keyword: Some("ad".to_string()),
        role: Some("editor".to_string()),
    };
    let (clause, params) =
        admin_user_filter_clause("wp_users", "wp_usermeta", "wp_capabilities", &filter);

    assert!(clause.starts_with("WHERE 1 = 1"));
    assert!(clause.contains("user_login LIKE ? ESCAPE '!'"));
    assert!(clause.contains("user_email LIKE ? ESCAPE '!'"));
    assert!(clause.contains("display_name LIKE ? ESCAPE '!'"));
    assert!(clause.contains("EXISTS (SELECT 1 FROM wp_usermeta um"));
    assert!(clause.contains("um.meta_key = ?"));
    assert_eq!(
        params,
        vec![
            AdminFilterParam::Text("%ad%".to_string()),
            AdminFilterParam::Text("%ad%".to_string()),
            AdminFilterParam::Text("%ad%".to_string()),
            AdminFilterParam::Text("wp_capabilities".to_string()),
            AdminFilterParam::Text("%\"editor\"%".to_string()),
        ]
    );

    let (empty_clause, empty_params) = admin_user_filter_clause(
        "wp_users",
        "wp_usermeta",
        "wp_capabilities",
        &AdminUserFilter::default(),
    );
    assert_eq!(empty_clause, "WHERE 1 = 1");
    assert!(empty_params.is_empty());

    let normalized = AdminUserFilter {
        keyword: Some("  ".to_string()),
        role: Some(" all ".to_string()),
    }
    .normalized();
    assert_eq!(normalized.keyword, None);
    assert_eq!(normalized.role.as_deref(), Some("all"));
    assert!(normalized.has_extra_conditions());
}

#[tokio::test]
async fn admin_user_filter_paginates_and_delete_reassigns_posts() {
    let repo = sqlite_repo().await;
    let new_user = |login: &str, email: &str, role: &str| NewAdminUser {
        user_login: login.to_string(),
        user_email: email.to_string(),
        display_name: format!("显示名 {login}"),
        password_hash: "$P$BL3.D7YbVkiv1TpUhQyyXtDGn.25O.0".to_string(),
        roles: vec![role.to_string()],
    };

    let author_id = repo
        .create_admin_user(&new_user(
            "u-filter-author",
            "u-filter-author@example.test",
            "author",
        ))
        .await
        .expect("新建作者用户失败");
    let editor_id = repo
        .create_admin_user(&new_user(
            "u-filter-editor",
            "u-filter-editor@example.test",
            "editor",
        ))
        .await
        .expect("新建编辑用户失败");

    // 关键词 + 分页：只取 1 条，总数应仍为 2。
    let keyword = AdminUserFilter {
        keyword: Some("u-filter-".to_string()),
        role: None,
    }
    .normalized();
    let total = repo
        .count_users_filtered(&keyword)
        .await
        .expect("用户筛选计数失败");
    assert_eq!(total, 2);
    let page_one = repo
        .list_users_filtered(&keyword, 1, 0)
        .await
        .expect("用户筛选首页失败");
    let page_two = repo
        .list_users_filtered(&keyword, 1, 1)
        .await
        .expect("用户筛选次页失败");
    assert_eq!(page_one.len(), 1);
    assert_eq!(page_two.len(), 1);
    assert_ne!(page_one[0].id, page_two[0].id, "分页两页应是不同用户");

    // 角色筛选：只命中 editor。
    let by_role = AdminUserFilter {
        keyword: None,
        role: Some("editor".to_string()),
    }
    .normalized();
    let editors = repo
        .list_users_filtered(&by_role, 10, 0)
        .await
        .expect("角色筛选失败");
    assert_eq!(editors.len(), 1);
    assert_eq!(editors[0].id, editor_id);

    // 删除 + 内容转移：作者的文章改归 editor。
    let post = repo
        .upsert_post(&PostWriteRequest {
            title: "待转移文章".to_string(),
            content: "正文".to_string(),
            excerpt: String::new(),
            slug: "reassign-sample".to_string(),
            status: "draft".to_string(),
            post_type: "post".to_string(),
            author_id: Some(author_id),
            comment_status: "open".to_string(),
            terms: vec![],
            parent_id: None,
            menu_order: None,
            thumbnail_id: None,
            scheduled_at: None,
            password: None,
            format: None,
        })
        .await
        .expect("新建待转移文章失败");

    repo.delete_user(author_id, Some(editor_id))
        .await
        .expect("删除用户并转移内容失败");
    let moved = repo
        .get_post_by_id(post)
        .await
        .expect("回读文章失败")
        .expect("文章应保留");
    assert_eq!(moved.author_id, editor_id, "文章作者应转移给接收者");
    assert!(
        repo.list_admin_users()
            .await
            .expect("读取用户列表失败")
            .iter()
            .all(|user| user.id != author_id),
        "被删用户不应再出现在列表里"
    );
    let repeat = repo
        .delete_user(author_id, None)
        .await
        .expect_err("重复删除应报错");
    assert!(
        matches!(repeat, RepoError::NotFound(_)),
        "重复删除应返回 NotFound，实际 {repeat:?}"
    );
    assert!(
        repo.delete_user(editor_id, Some(editor_id)).await.is_err(),
        "不能把内容转移给自己"
    );

    // 内容保留为无主：删除后文章仍在，作者归零。
    repo.delete_user(editor_id, None)
        .await
        .expect("删除编辑用户失败");
    let orphaned = repo
        .get_post_by_id(post)
        .await
        .expect("回读无主文章失败")
        .expect("文章应保留");
    assert_eq!(orphaned.author_id, 0, "不指定接收者时作者应归零");

    repo.delete_post_permanently(post)
        .await
        .expect("清理样本文章失败");
}

#[tokio::test]
async fn trash_sweep_only_picks_expired_trash_and_clears_old_spam() {
    let repo = sqlite_repo().await;

    let make = |slug: &str, status: &str| PostWriteRequest {
        title: format!("清理样本 {slug}"),
        content: "正文".to_string(),
        excerpt: String::new(),
        slug: slug.to_string(),
        status: status.to_string(),
        post_type: "post".to_string(),
        author_id: Some(1),
        comment_status: "open".to_string(),
        terms: vec![],
        parent_id: None,
        menu_order: None,
        thumbnail_id: None,
        scheduled_at: None,
        password: None,
        format: None,
    };

    let expired = repo
        .upsert_post(&make("sweep-expired", "trash"))
        .await
        .expect("超期回收站样本新建失败");
    let fresh = repo
        .upsert_post(&make("sweep-fresh", "trash"))
        .await
        .expect("未超期回收站样本新建失败");
    let published = repo
        .upsert_post(&make("sweep-published", "publish"))
        .await
        .expect("已发布样本新建失败");

    // 只有回收站文章参与判定：已发布文章的 post_modified_gmt 也改旧，仍不应被选中。
    for (id, stamp) in [
        (expired, "2020-01-01 00:00:00"),
        (fresh, crate::repo::now_datetime_string().as_str()),
        (published, "2020-01-01 00:00:00"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {posts} SET post_modified_gmt = ? WHERE ID = ?",
            posts = repo.posts,
        )))
        .bind(stamp)
        .bind(id)
        .execute(&repo.pool)
        .await
        .expect("改修改时间失败");
    }

    let expired_ids = repo
        .list_expired_trash_ids(30)
        .await
        .expect("回收站超期查询失败");
    assert_eq!(expired_ids, vec![expired], "只应选中超过 30 天的回收站文章");

    // 垃圾评论：一条 40 天前、一条今天，只删旧的。
    let old_spam = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: published,
                author: "旧垃圾".to_string(),
                content: "旧垃圾评论".to_string(),
                email: Some("old-spam@example.test".to_string()),
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Spam,
        )
        .await
        .expect("旧垃圾评论新建失败");
    let new_spam = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: published,
                author: "新垃圾".to_string(),
                content: "新垃圾评论".to_string(),
                email: Some("new-spam@example.test".to_string()),
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Spam,
        )
        .await
        .expect("新垃圾评论新建失败");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {comments} SET comment_date_gmt = ? WHERE comment_ID = ?",
        comments = repo.comments,
    )))
    .bind("2020-01-01 00:00:00")
    .bind(old_spam)
    .execute(&repo.pool)
    .await
    .expect("改评论时间失败");

    let removed = repo
        .delete_expired_junk_comments(30)
        .await
        .expect("垃圾评论清理失败");
    assert_eq!(removed, 1, "只应删除超过 30 天的垃圾评论");

    let remaining = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT comment_ID FROM {comments} WHERE comment_ID IN (?, ?)",
        comments = repo.comments,
    )))
    .bind(old_spam)
    .bind(new_spam)
    .fetch_all(&repo.pool)
    .await
    .expect("回读评论失败");
    assert_eq!(remaining.len(), 1, "新垃圾评论应保留");
    let kept: i64 = remaining[0]
        .try_get("comment_ID")
        .expect("读取评论 ID 失败");
    assert_eq!(kept, new_spam);

    for id in [expired, fresh, published] {
        let _ = repo.delete_post_permanently(id).await;
    }
}
#[tokio::test]
async fn comment_notify_targets_returns_post_author_parent_and_commenter() {
    let repo = sqlite_repo().await;
    let post = repo
        .get_post_by_slug("hello-wordpress-rust")
        .await
        .expect("文章详情查询失败")
        .expect("首篇文章应存在");
    let users = repo.list_admin_users().await.expect("用户列表读取失败");
    let author_email = users
        .iter()
        .find(|user| user.id == post.author_id)
        .map(|user| user.user_email.clone())
        .unwrap_or_default();
    assert!(!author_email.is_empty(), "样例库应有文章作者邮箱");

    let parent_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "父评论者".into(),
                content: "父级留言".into(),
                email: Some("parent@example.test".into()),
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id: 0,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("父评论落库失败");
    let child_id = repo
        .create_comment(
            &CommentWriteRequest {
                post_id: post.id,
                author: "子评论者".into(),
                content: "回复父级留言".into(),
                email: Some("child@example.test".into()),
                url: None,
                comment_ip: None,
                agent: None,
                user_id: 0,
                parent_id,
            },
            CommentVerdict::Approved,
        )
        .await
        .expect("子评论落库失败");

    let child_targets = repo
        .comment_notify_targets(post.id, child_id)
        .await
        .expect("收件人查询失败");
    assert_eq!(child_targets.post_author_email, author_email);
    assert_eq!(child_targets.parent_author_email, "parent@example.test");
    assert_eq!(child_targets.commenter_email, "child@example.test");
    assert_eq!(child_targets.comment_parent, parent_id);

    // 非回复：没有父评论作者。
    let root_targets = repo
        .comment_notify_targets(post.id, parent_id)
        .await
        .expect("收件人查询失败");
    assert_eq!(root_targets.parent_author_email, "");
    assert_eq!(root_targets.comment_parent, 0);

    // 文章 ID 与评论不匹配时返回空快照，不报错。
    let miss = repo
        .comment_notify_targets(post.id + 1000, child_id)
        .await
        .expect("越界查询失败");
    assert_eq!(miss, CommentNotifyTargets::default());
}
