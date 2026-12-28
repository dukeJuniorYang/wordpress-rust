//! 集成测试骨架。
//!
//! 这里从外部 crate 视角引用 `wordpress_rust` 库的公开 API，验证跨模块链接与纯函数行为。
//! 仓库内 `src/**#[cfg(test)]` 仍是单元测试层；需要数据库、文件系统或真实 HTTP 服务的
//! 用例（仓库层读写、处理器路由、媒体上传）在对应切片阶段补到本目录，不走单元测试。

use wordpress_rust::models::{AdminCredential, AdminUser};
use wordpress_rust::util::html_escape;

#[test]
fn html_escape_escapes_special_characters() {
    let escaped = html_escape(r#"<a href="x">&'"#);
    assert_eq!(escaped, "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
}

#[test]
fn credential_into_user_drops_password_field() {
    let credential = AdminCredential {
        id: 7,
        user_login: "admin".to_string(),
        display_name: "站点管理员".to_string(),
        user_pass: "secret-hash".to_string(),
    };
    let user: AdminUser = credential.into_user();
    assert_eq!(user.id, 7);
    assert_eq!(user.user_login, "admin");
    assert_eq!(user.display_name, "站点管理员");
}
