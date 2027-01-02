//! WordPress 用户口令哈希校验与升级（对应 `wp_check_password` / `wp_password_needs_rehash`）。
//!
//! 支持格式与 WordPress 6.8+ 保持一致：
//! - `strlen(hash) <= 32`：按旧版 MD5 十六进制校验；
//! - `$wp` 前缀：先做 `base64(HMAC-SHA384(password, "wp-sha384"))` 预哈希，再对余下 bcrypt 校验；
//! - `$P$` 前缀：phpass portable 哈希校验；
//! - 其他（`$2y$` / `$2a$` / `$2b$` 等）：按原生 bcrypt 校验。
//!
//! 登录成功后可按 `password_needs_rehash` 判断并用 `hash_wp_password` 生成当前默认 `$wp$2y$` 哈希。
//!
//! 安全边界：phpass 迭代指数限制在 7..=18，避免异常哈希导致超长 CPU 消耗；口令超过 4096 字节直接判失败（与 WP 一致）。

use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha384;

const PHPASS_ITOA64: &[u8; 64] =
    b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const MAX_PASSWORD_LEN: usize = 4096;
const MIN_PHPASS_LOG2: u32 = 7;
const MAX_PHPASS_LOG2: u32 = 18;
const WP_PREHASH_KEY: &[u8] = b"wp-sha384";
/// 当前 WordPress 默认 bcrypt cost（`PASSWORD_BCRYPT` 默认选项，与 bcrypt crate 默认一致）。
pub const WP_BCRYPT_COST: u32 = 12;

/// 按 WordPress 口径校验明文口令与 `wp_users.user_pass`。
pub fn verify_wp_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return false;
    }
    // 与 WP 一致：短哈希（<=32 字节）按旧版 MD5 校验。
    if hash.len() <= 32 {
        let digest = md5::compute(password.as_bytes());
        let expected = format!("{digest:x}");
        return constant_time_eq(expected.as_bytes(), hash.as_bytes());
    }
    if password.len() > MAX_PASSWORD_LEN {
        return false;
    }
    if let Some(rest) = hash.strip_prefix("$wp") {
        let prehash = wp_prehash(password);
        return bcrypt_verify(&prehash, rest);
    }
    if hash.starts_with("$P$") {
        return verify_phpass(password, hash);
    }
    bcrypt_verify(password, hash)
}

/// 生成 WordPress 6.8+ 默认口令哈希：`$wp$2y$12$...`。
///
/// 使用通过校验的原始口令文本做预哈希，保证同一输入可再次校验；口令超过 4096 字节返回 `None`（WP 记为 `*`）。
pub fn hash_wp_password(password: &str) -> Option<String> {
    if password.len() > MAX_PASSWORD_LEN {
        return None;
    }
    let prehash = wp_prehash(password);
    let parts = bcrypt::hash_with_result(prehash, WP_BCRYPT_COST).ok()?;
    let bcrypt_hash = parts.format_for_version(bcrypt::Version::TwoY);
    Some(format!("$wp{bcrypt_hash}"))
}

/// 判断已存哈希是否需要升级到当前默认 `$wp$2y$12$`（对应 `wp_password_needs_rehash`）。
///
/// 非 `$wp$2y$` 前缀（phpass、MD5、原生 bcrypt 等）一律需要升级；已是 `$wp$2y$` 时仅当 cost 不等于默认值才升级。
pub fn password_needs_rehash(hash: &str) -> bool {
    let Some(rest) = hash.strip_prefix("$wp$2y$") else {
        return true;
    };
    let Some(cost) = rest.get(0..2).and_then(|value| value.parse::<u32>().ok()) else {
        return true;
    };
    if !rest.as_bytes()[..2].iter().all(u8::is_ascii_digit) {
        return true;
    }
    cost != WP_BCRYPT_COST
}

/// WordPress 6.8+ bcrypt 预哈希：base64(HMAC-SHA384(password, "wp-sha384"))。
fn wp_prehash(password: &str) -> String {
    let mut mac = Hmac::<Sha384>::new_from_slice(WP_PREHASH_KEY).expect("HMAC 接受任意长度密钥");
    mac.update(password.as_bytes());
    let digest = mac.finalize().into_bytes();
    base64::engine::general_purpose::STANDARD.encode(digest)
}

fn bcrypt_verify(password: &str, hash: &str) -> bool {
    bcrypt::verify(password, hash).unwrap_or_default()
}

fn verify_phpass(password: &str, stored: &str) -> bool {
    let setting = stored.as_bytes();
    if setting.len() < 34 {
        return false;
    }
    // 与 phpass crypt_private 对齐：支持 $P$ 与 $H$。
    let id = &setting[..3];
    if id != b"$P$" && id != b"$H$" {
        return false;
    }
    let Some(log2) = PHPASS_ITOA64.iter().position(|&c| c == setting[3]) else {
        return false;
    };
    let log2 = log2 as u32;
    if !(MIN_PHPASS_LOG2..=MAX_PHPASS_LOG2).contains(&log2) {
        return false;
    }
    let count = 1u32 << log2;
    let salt = &setting[4..12];
    if salt.len() != 8 {
        return false;
    }

    let mut buffer = Vec::with_capacity(salt.len() + password.len());
    buffer.extend_from_slice(salt);
    buffer.extend_from_slice(password.as_bytes());
    let mut hash = md5::compute(&buffer).0;

    buffer.clear();
    buffer.extend_from_slice(password.as_bytes());
    let password_bytes = buffer.clone();
    let mut combined = Vec::with_capacity(16 + password.len());
    for _ in 0..count {
        combined.clear();
        combined.extend_from_slice(&hash);
        combined.extend_from_slice(&password_bytes);
        hash = md5::compute(&combined).0;
    }

    let mut expected = String::with_capacity(34);
    expected.push_str(&stored[..12]);
    expected.push_str(&phpass_encode64(&hash, 16));
    constant_time_eq(expected.as_bytes(), stored.as_bytes())
}

/// phpass 变体 base64 编码（与 `PasswordHash::encode64` 一致）。
fn phpass_encode64(input: &[u8], count: usize) -> String {
    let mut output = String::new();
    let mut i = 0usize;
    while i < count {
        let mut value = input[i] as u32;
        i += 1;
        output.push(PHPASS_ITOA64[(value & 0x3f) as usize] as char);
        if i < count {
            value |= (input[i] as u32) << 8;
        }
        output.push(PHPASS_ITOA64[((value >> 6) & 0x3f) as usize] as char);
        if i >= count {
            break;
        }
        i += 1;
        if i < count {
            value |= (input[i] as u32) << 16;
        }
        output.push(PHPASS_ITOA64[((value >> 12) & 0x3f) as usize] as char);
        if i >= count {
            break;
        }
        i += 1;
        output.push(PHPASS_ITOA64[((value >> 18) & 0x3f) as usize] as char);
    }
    output
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// 文章查看口令 Cookie 名（对齐 WP `wp-postpass_` + `COOKIEHASH` 的站点级单 Cookie 语义）。
pub const POSTPASS_COOKIE: &str = "wp_rust_postpass";
/// 口令 Cookie 有效期：10 天（对齐 `wp-login.php?action=postpass` 的 `post_password_expires` 默认值）。
pub const POSTPASS_MAX_AGE_SECS: i64 = 10 * 24 * 60 * 60;
/// 派生 Cookie 值用的固定盐。WP 用 `wp-config.php` 的盐 + phpass 哈希，本项目没有盐值设施，
/// 用固定盐做 HMAC：Cookie 里同样只放哈希、不放明文，比较同样经由哈希完成。
const POSTPASS_HASH_KEY: &[u8] = b"wp-rust-postpass";

/// 文章口令 → Cookie 值：`hex(HMAC-SHA256(盐, 口令))`。
pub fn postpass_token(password: &str) -> String {
    let mut mac = Hmac::<Sha384>::new_from_slice(POSTPASS_HASH_KEY).expect("HMAC 接受任意长度密钥");
    mac.update(password.as_bytes());
    let digest = mac.finalize().into_bytes();
    // 只取前 16 字节转十六进制，足够抗碰撞且 Cookie 更短。
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 校验请求携带的口令 Cookie 是否对应这篇文章的当前口令。
///
/// 语义对齐 `post_password_required()`：Cookie 缺失或不匹配都要口令；文章无口令时永远不需要。
pub fn postpass_cookie_matches(cookie_value: Option<&str>, password: &str) -> bool {
    if password.is_empty() {
        return true;
    }
    let Some(value) = cookie_value else {
        return false;
    };
    constant_time_eq(value.as_bytes(), postpass_token(password).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 以下向量由独立实现（passlib phpass / python bcrypt + hashlib.hmac）生成。
    const PASSWORD: &str = "WpTest!2026";
    const PHPASS_HASH: &str = "$P$BL3.D7YbVkiv1TpUhQyyXtDGn.25O.0";
    const BCRYPT_2Y_HASH: &str = "$2y$04$L5HAbgr8bHu0of2l9MYVvOH9zTUqBKxDwx/c79TfrZrjv4oK71B9q";
    const WP_BCRYPT_HASH: &str = "$wp$2y$04$BJrHH3tprp4idg6HP6qmIOKhdaWo.9eANpqqtPFetaGYlPAS7aGq.";
    const WP_BCRYPT_LONG_HASH: &str =
        "$wp$2y$04$zPpqVxUfrbVD6IIShKvJ2eqqdOSbmcGOMVvba9r/bV4H7dm5wSkeu";
    const MD5_HASH: &str = "fa5dbbb85fc4a907f6a2949cb34f7aa8";

    #[test]
    fn verifies_phpass_portable_hash() {
        assert!(verify_wp_password(PASSWORD, PHPASS_HASH));
        assert!(!verify_wp_password("wrong-password", PHPASS_HASH));
    }

    #[test]
    fn verifies_vanilla_bcrypt_2y_hash() {
        assert!(verify_wp_password(PASSWORD, BCRYPT_2Y_HASH));
        assert!(!verify_wp_password("wrong-password", BCRYPT_2Y_HASH));
    }

    #[test]
    fn verifies_wordpress_prehashed_bcrypt_hash() {
        assert!(verify_wp_password(PASSWORD, WP_BCRYPT_HASH));
        assert!(!verify_wp_password("wrong-password", WP_BCRYPT_HASH));
    }

    #[test]
    fn wordpress_prehash_keeps_long_password_tail() {
        let long_password = format!("{}Tail2026!", "A".repeat(80));
        assert!(verify_wp_password(&long_password, WP_BCRYPT_LONG_HASH));
        let truncated = "A".repeat(80);
        assert!(!verify_wp_password(&truncated, WP_BCRYPT_LONG_HASH));
    }

    #[test]
    fn verifies_legacy_md5_hash() {
        assert!(verify_wp_password(PASSWORD, MD5_HASH));
        assert!(!verify_wp_password("wrong-password", MD5_HASH));
    }

    #[test]
    fn rejects_placeholders_unknown_and_malformed_hashes() {
        for hash in [
            "",
            "*",
            "PLACEHOLDER_NOT_A_REAL_HASH",
            "$P$invalid",
            "$P$z000000000000000000000000000000000",
            "$2y$04$not-a-valid-bcrypt-hash",
            "$argon2id$v=19$m=65536,t=4,p=1$abc$def",
        ] {
            assert!(!verify_wp_password(PASSWORD, hash), "不应通过: {hash}");
        }
    }

    #[test]
    fn rejects_password_longer_than_wordpress_limit() {
        let long_password = "a".repeat(MAX_PASSWORD_LEN + 1);
        assert!(!verify_wp_password(&long_password, WP_BCRYPT_HASH));
        assert!(!verify_wp_password(&long_password, PHPASS_HASH));
    }

    #[test]
    fn generates_wordpress_bcrypt_hash_and_round_trips() {
        let hash = hash_wp_password(PASSWORD).expect("生成 $wp$2y$ 哈希失败");
        assert!(hash.starts_with("$wp$2y$12$"), "hash={hash}");
        assert!(verify_wp_password(PASSWORD, &hash));
        assert!(!verify_wp_password("wrong-password", &hash));
        assert!(!password_needs_rehash(&hash));
        assert_eq!(
            hash_wp_password(&"a".repeat(MAX_PASSWORD_LEN + 1)),
            None,
            "超过 4096 字节的 WP 口令不生成可匹配哈希"
        );
    }

    #[test]
    fn rehash_rules_follow_wordpress_bcrypt_defaults() {
        for hash in [
            PHPASS_HASH,
            MD5_HASH,
            BCRYPT_2Y_HASH,
            WP_BCRYPT_HASH,
            WP_BCRYPT_LONG_HASH,
        ] {
            assert!(password_needs_rehash(hash), "应升级: {hash}");
        }
        assert!(password_needs_rehash("$wp$2y$10$abc"), "cost 10 应升级");
        assert!(password_needs_rehash("$wp$2b$12$abc"), "非 2y 前缀应升级");
        assert!(password_needs_rehash("$wp$2y$xx$abc"), "非法 cost 应升级");
        assert!(
            !password_needs_rehash("$wp$2y$12$abc"),
            "已是当前默认不升级"
        );
    }

    #[test]
    fn postpass_cookie_matches_only_matching_password() {
        let token = postpass_token("hunter2");
        assert!(postpass_cookie_matches(Some(&token), "hunter2"));
        assert!(!postpass_cookie_matches(Some(&token), "hunter3"));
        assert!(!postpass_cookie_matches(None, "hunter2"));
        // 无口令的文章永远不需要口令（对齐 `post_password_required()` 的短路）。
        assert!(postpass_cookie_matches(None, ""));
        // 不同口令必然得到不同 Cookie 值，且值里不含明文。
        assert_ne!(token, postpass_token("hunter3"));
        assert!(!token.contains("hunter2"));
        assert_eq!(token.len(), 32, "16 字节哈希转十六进制");
    }
}
