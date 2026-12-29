use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize)]
pub struct SeedSite {
    pub title: String,
    pub tagline: String,
    pub home: String,
    pub posts_per_page: i64,
    pub permalink_structure: String,
    #[serde(default)]
    pub timezone_string: String,
    #[serde(default)]
    pub gmt_offset: f64,
    #[serde(default)]
    pub date_format: String,
    #[serde(default)]
    pub time_format: String,
    #[serde(default)]
    pub comments_per_page: i64,
    #[serde(default)]
    pub comment_order: String,
    #[serde(default)]
    pub thread_comments: i64,
    #[serde(default)]
    pub thread_comments_depth: i64,
    #[serde(default)]
    pub show_on_front: String,
    #[serde(default)]
    pub page_on_front: i64,
    #[serde(default)]
    pub page_for_posts: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedUser {
    #[serde(rename = "ID")]
    pub id: i64,
    #[serde(default)]
    pub user_login: String,
    #[serde(default)]
    pub user_pass: String,
    #[serde(default)]
    pub user_nicename: String,
    #[serde(default)]
    pub user_email: String,
    #[serde(default)]
    pub user_url: String,
    #[serde(default)]
    pub user_registered: String,
    pub display_name: String,
    /// `wp_usermeta` 昵称（`nickname`），用于显示名回退链。
    #[serde(default)]
    pub nickname: String,
    /// `wp_usermeta` 名（`first_name`），用于显示名回退链。
    #[serde(default)]
    pub first_name: String,
    /// `wp_usermeta` 姓（`last_name`），用于显示名回退链。
    #[serde(default)]
    pub last_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedTerm {
    pub term_id: i64,
    pub name: String,
    pub slug: String,
    pub taxonomy: String,
    pub description: String,
    pub parent: i64,
    pub count: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedPost {
    #[serde(rename = "ID")]
    pub id: i64,
    pub post_author: i64,
    pub post_date: String,
    pub post_title: String,
    pub post_excerpt: String,
    pub post_name: String,
    pub post_status: String,
    pub post_type: String,
    pub comment_count: i64,
    pub post_modified: String,
    pub post_content: String,
    pub comment_status: String,
    #[serde(default)]
    pub post_parent: i64,
    #[serde(default)]
    pub menu_order: i64,
    #[serde(default)]
    pub post_mime_type: String,
    pub terms: Vec<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedPostMeta {
    pub meta_id: i64,
    pub post_id: i64,
    pub meta_key: String,
    pub meta_value: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedComment {
    #[serde(rename = "comment_ID")]
    pub id: i64,
    #[serde(rename = "comment_post_ID")]
    pub post_id: i64,
    #[serde(rename = "comment_author")]
    pub author: String,
    #[serde(rename = "comment_author_email")]
    #[serde(default)]
    pub email: String,
    #[serde(rename = "comment_author_url")]
    #[serde(default)]
    pub url: String,
    #[serde(rename = "comment_author_IP")]
    #[serde(default)]
    pub ip: String,
    #[serde(rename = "comment_date")]
    pub date: String,
    #[serde(rename = "comment_content")]
    pub content: String,
    #[serde(rename = "comment_approved")]
    pub approved: String,
    #[serde(rename = "comment_agent")]
    #[serde(default)]
    pub agent: String,
    #[serde(rename = "comment_type")]
    pub comment_type: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SeedData {
    pub site: SeedSite,
    pub users: Vec<SeedUser>,
    pub terms: Vec<SeedTerm>,
    pub posts: Vec<SeedPost>,
    pub comments: Vec<SeedComment>,
    #[serde(default)]
    pub postmeta: Vec<SeedPostMeta>,
}

pub fn load_seed() -> anyhow::Result<SeedData> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/sample-data.json");
    let text = std::fs::read_to_string(path)?;
    let data = serde_json::from_str::<SeedData>(&text)?;
    Ok(data)
}
