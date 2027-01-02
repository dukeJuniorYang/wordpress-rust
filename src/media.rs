use axum::{
    Extension, Json,
    extract::{Form, Multipart, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path as FsPath, PathBuf};

use crate::error::RepoError;
use crate::models::{
    AdminUser, AttachmentImageMeta, AttachmentImageSize, AttachmentMetadata, AttachmentRecord,
    AttachmentUpdateRequest, AttachmentWriteRequest, MediaItem, SiteOptions,
};
use crate::state::AppState;
use crate::util::html_escape;
use tracing::error;

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct MediaQuery {
    q: Option<String>,
    /// 页码，参数名对齐 WP 后台 `paged`；`page` 为兼容别名。
    #[serde(rename = "paged", alias = "page")]
    page: Option<i64>,
}

pub const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 12_000;

/// WP `big_image_size_threshold` 缺省值：原图任一边超过该值时另存 `-scaled` 作为 full，
/// 原图文件仍留在磁盘上（G-29）。
pub const BIG_IMAGE_SIZE_THRESHOLD: u32 = 2560;

/// WP `max_srcset_image_width` 缺省值：`srcset` 候选宽度超过该值一律剔除（G-28）。
pub const MAX_SRCSET_IMAGE_WIDTH: u32 = 2048;

/// WP 默认注册的派生尺寸集（`wp_get_registered_image_subsizes()`）：
/// `thumbnail`（150×150 裁剪）/ `medium`（300）/ `medium_large`（768）/ `large`（1024）/
/// `1536x1536` / `2048x2048`。宽度为 0 表示该档不启用，高度为 0 表示不限高（等比缩放宽）。
#[derive(Clone, Copy, Debug)]
pub struct DerivedSizes {
    pub thumbnail: (u32, u32),
    pub medium: (u32, u32),
    pub large: (u32, u32),
    pub medium_large: u32,
    pub size_1536: u32,
    pub size_2048: u32,
}

impl DerivedSizes {
    const DEFAULT_THUMBNAIL: (u32, u32) = (150, 150);
    const DEFAULT_MEDIUM: (u32, u32) = (300, 0);
    const DEFAULT_LARGE: (u32, u32) = (1024, 0);
    /// `medium_large` / `1536x1536` / `2048x2048` 由 `_wp_add_additional_image_sizes()` 固定注册，
    /// WP 后台「媒体设置」不暴露，故此处不读站点选项。
    pub const MEDIUM_LARGE: u32 = 768;
    pub const SIZE_1536: u32 = 1536;
    pub const SIZE_2048: u32 = 2048;

    /// 默认尺寸集（对齐 WP 各尺寸的注册缺省值）。
    pub fn defaults() -> Self {
        Self {
            thumbnail: Self::DEFAULT_THUMBNAIL,
            medium: Self::DEFAULT_MEDIUM,
            large: Self::DEFAULT_LARGE,
            medium_large: Self::MEDIUM_LARGE,
            size_1536: Self::SIZE_1536,
            size_2048: Self::SIZE_2048,
        }
    }

    /// 从站点选项构造；宽度 ≤0 时回退对应默认档，避免零边界生成异常派生图。
    /// 高度 0 保留为「不限高」，与 WP `medium_size_h` / `large_size_h` 缺省 0 同义。
    pub fn from_options(options: &crate::models::SiteOptions) -> Self {
        let normalize = |width: i64, height: i64, default: (u32, u32)| {
            let width = width.max(0) as u32;
            if width == 0 {
                default
            } else {
                (width, height.max(0) as u32)
            }
        };
        Self {
            thumbnail: normalize(
                options.thumbnail_size_w,
                options.thumbnail_size_h,
                Self::DEFAULT_THUMBNAIL,
            ),
            medium: normalize(
                options.medium_size_w,
                options.medium_size_h,
                Self::DEFAULT_MEDIUM,
            ),
            large: normalize(
                options.large_size_w,
                options.large_size_h,
                Self::DEFAULT_LARGE,
            ),
            medium_large: Self::MEDIUM_LARGE,
            size_1536: Self::SIZE_1536,
            size_2048: Self::SIZE_2048,
        }
    }

    /// 注册尺寸清单：名称、宽、高、是否裁剪；顺序对齐 WP 生成优先级
    /// （`medium` → `large` → `thumbnail` → `medium_large`，其余随后）。
    pub fn registered(&self) -> [(&'static str, u32, u32, bool); 6] {
        [
            ("medium", self.medium.0, self.medium.1, false),
            ("large", self.large.0, self.large.1, false),
            (
                "thumbnail",
                self.thumbnail.0,
                self.thumbnail.1,
                self.thumbnail.1 > 0,
            ),
            ("medium_large", self.medium_large, 0, false),
            ("1536x1536", self.size_1536, self.size_1536, false),
            ("2048x2048", self.size_2048, self.size_2048, false),
        ]
    }
}
const MEDIA_PER_PAGE: i64 = 10;
const UPLOAD_URL_PREFIX: &str = "/wp-content/uploads";

#[derive(Clone, Debug)]
struct StoredMedia {
    base: String,
    file_path: String,
    mime_type: &'static str,
    metadata: AttachmentMetadata,
    file_abs: PathBuf,
    derived: Vec<PathBuf>,
    /// 保留件（G-29）：上传原图字节始终留在磁盘；当 `file_path` 指向 `-scaled` / `-rotated`
    /// 时，这里记录原图绝对路径，供失败回滚清理。
    preserved: Vec<PathBuf>,
}

struct UploadFailure {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl UploadFailure {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "upload_bad_request",
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "upload_internal",
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "upload_conflict",
            message: message.into(),
        }
    }

    /// 稳定机器可读错误标识，仅用于结构化日志与后续 API 扩展；不进入对外响应体。
    fn code(&self) -> &'static str {
        self.code
    }
}

fn upload_url(file_path: &str) -> String {
    format!(
        "{}/{}",
        UPLOAD_URL_PREFIX,
        file_path.trim_start_matches('/')
    )
}

/// 解析 `_wp_attachment_metadata` 的 JSON（G-18）：空值、坏 JSON、缺宽高一律视为没有元数据，
/// 前台据此退回单张 `src`，不输出半残的 `srcset`。
pub fn attachment_metadata_from_json(raw: &str) -> Option<AttachmentMetadata> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str::<AttachmentMetadata>(raw)
        .ok()
        .filter(|metadata| metadata.width > 0 && metadata.height > 0)
}

/// 从 `_wp_attachment_metadata` 生成 `srcset` 候选串（G-18 / G-28）。
///
/// 口径对齐 `wp_calculate_image_srcset()`：候选 = 全部派生档 + full，按宽度升序、同宽度去重；
/// 宽度超过 `max_srcset_image_width`（缺省 2048）的候选剔除，因此超过 2048 的 full 不进 srcset；
/// 少于两个候选时返回 `None`，避免输出只剩一张图的 `srcset`。
pub fn srcset_from_metadata(metadata: &AttachmentMetadata) -> Option<String> {
    if metadata.width == 0 || metadata.file.is_empty() {
        return None;
    }
    let mut entries: Vec<(u32, String)> = metadata
        .sizes
        .values()
        .filter(|size| size.width > 0 && !size.file.is_empty())
        .map(|size| (size.width, upload_url(&size.file)))
        .collect();
    entries.push((metadata.width, upload_url(&metadata.file)));
    entries.retain(|(width, _)| *width <= MAX_SRCSET_IMAGE_WIDTH);
    entries.sort_by_key(|(width, _)| *width);
    entries.dedup_by_key(|(width, _)| *width);
    if entries.len() < 2 {
        return None;
    }
    Some(
        entries
            .iter()
            .map(|(width, url)| format!("{url} {width}w"))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// `img` 的 `sizes` 提示：原图宽度即展示上限（WP 前台图片默认按容器等比缩放）。
pub fn sizes_attr(metadata: &AttachmentMetadata) -> String {
    format!(
        "(max-width: {width}px) 100vw, {width}px",
        width = metadata.width
    )
}

/// 图片旋转角度解析：只接受 WP 图片编辑器对应的三档 90 / 180 / 270。
pub fn parse_rotation_degrees(input: &str) -> Option<u32> {
    match input.trim() {
        "90" => Some(90),
        "180" => Some(180),
        "270" => Some(270),
        _ => None,
    }
}

/// 按顺时针角度旋转已解码的图（纯函数，便于单测宽高互换口径）。
fn rotate_image(img: &DynamicImage, degrees: u32) -> Option<DynamicImage> {
    match degrees {
        90 => Some(img.rotate90()),
        180 => Some(img.rotate180()),
        270 => Some(img.rotate270()),
        _ => None,
    }
}

/// 取文件扩展名（大写，用于类型徽章）；无扩展名返回空串。
fn file_extension(file_path: &str) -> String {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext.to_uppercase(),
        _ => String::new(),
    }
}

/// 非图片附件的类型徽章占位：优先显示扩展名，无扩展名时回退 MIME 子类型。
fn type_badge(file_path: &str, mime_type: &str) -> String {
    let ext = file_extension(file_path);
    let label = if ext.is_empty() {
        mime_type.rsplit('/').next().unwrap_or("文件").to_string()
    } else {
        ext
    };
    format!(r#"<span class="type-badge">{}</span>"#, html_escape(&label))
}

fn join_relative(dir: &str, file_name: &str) -> String {
    if dir.is_empty() {
        file_name.to_string()
    } else {
        format!("{dir}/{file_name}")
    }
}

fn media_item_from_record(record: &AttachmentRecord) -> MediaItem {
    let metadata: AttachmentMetadata = serde_json::from_str(&record.metadata).unwrap_or_default();
    let dir = record
        .file_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let thumbnail = metadata.sizes.get("thumbnail");
    let thumbnail_file = thumbnail.map(|size| join_relative(dir, &size.file));
    let url = if record.file_path.is_empty() {
        String::new()
    } else {
        upload_url(&record.file_path)
    };

    MediaItem {
        id: record.id,
        title: record.title.clone(),
        slug: record.slug.clone(),
        mime_type: record.mime_type.clone(),
        parent_id: record.parent_id,
        file_path: record.file_path.clone(),
        url,
        alt: record.alt.clone(),
        date: record.date.clone(),
        width: (metadata.width > 0).then_some(metadata.width),
        height: (metadata.height > 0).then_some(metadata.height),
        filesize: (metadata.filesize > 0).then_some(metadata.filesize),
        thumbnail_url: thumbnail_file.as_deref().map(upload_url),
        thumbnail_file,
        thumbnail_width: thumbnail.map(|size| size.width),
        thumbnail_height: thumbnail.map(|size| size.height),
    }
}

/// 删除附件时清点可移除的物理文件：原图 + 各派生档；被其他附件记录引用的共用文件保留。
fn collect_removable_files(target: &AttachmentRecord, others: &[AttachmentRecord]) -> Vec<String> {
    let metadata: AttachmentMetadata = serde_json::from_str(&target.metadata).unwrap_or_default();
    let dir = target
        .file_path
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or("");

    let mut candidates: Vec<String> = Vec::new();
    if !target.file_path.is_empty() {
        candidates.push(target.file_path.clone());
    }
    // G-29：`-scaled` / `-rotated` 之外的原始上传件也要随记录一起清理。
    if let Some(original) = metadata.original_image.as_deref() {
        candidates.push(join_relative(dir, original));
    }
    for size in metadata.sizes.values() {
        candidates.push(join_relative(dir, &size.file));
    }

    let mut referenced: HashSet<String> = HashSet::new();
    for other in others {
        if other.id == target.id {
            continue;
        }
        if !other.file_path.is_empty() {
            referenced.insert(other.file_path.clone());
        }
        let other_meta: AttachmentMetadata =
            serde_json::from_str(&other.metadata).unwrap_or_default();
        let other_dir = other
            .file_path
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("");
        if let Some(original) = other_meta.original_image.as_deref() {
            referenced.insert(join_relative(other_dir, original));
        }
        for size in other_meta.sizes.values() {
            referenced.insert(join_relative(other_dir, &size.file));
        }
    }

    candidates
        .into_iter()
        .filter(|rel| !rel.is_empty() && !referenced.contains(rel))
        .collect()
}

fn media_item_from_stored(
    id: i64,
    request: &AttachmentWriteRequest,
    stored: &StoredMedia,
) -> MediaItem {
    let dir = stored
        .file_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let thumbnail = stored.metadata.sizes.get("thumbnail");
    let thumbnail_file = thumbnail.map(|size| join_relative(dir, &size.file));
    MediaItem {
        id,
        title: request.title.clone(),
        slug: request.slug.clone(),
        mime_type: request.mime_type.clone(),
        parent_id: request.parent_id,
        file_path: stored.file_path.clone(),
        url: upload_url(&stored.file_path),
        alt: request.alt.clone(),
        date: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        width: Some(stored.metadata.width),
        height: Some(stored.metadata.height),
        filesize: Some(stored.metadata.filesize),
        thumbnail_url: thumbnail_file.as_deref().map(upload_url),
        thumbnail_file,
        thumbnail_width: thumbnail.map(|size| size.width),
        thumbnail_height: thumbnail.map(|size| size.height),
    }
}

fn detect_image_type(bytes: &[u8]) -> Result<(ImageFormat, &'static str, &'static str), String> {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => Ok((ImageFormat::Png, "image/png", "png")),
        Ok(ImageFormat::Jpeg) => Ok((ImageFormat::Jpeg, "image/jpeg", "jpg")),
        Ok(ImageFormat::Gif) => Ok((ImageFormat::Gif, "image/gif", "gif")),
        Ok(ImageFormat::WebP) => Ok((ImageFormat::WebP, "image/webp", "webp")),
        Ok(_) => Err("仅支持 PNG、JPEG、GIF、WebP 图片".to_string()),
        Err(_) => Err("无法识别的图片格式，仅支持 PNG、JPEG、GIF、WebP".to_string()),
    }
}

/// 解码图片并按 EXIF 方向在内存中转正；派生档与元数据宽高基于转正后的图。
/// 返回转正后的图、解析到的方向标记，以及嵌入的 ICC 色彩 profile（无则 `None`），
/// 供判断原图是否需要重编码落盘、以及重编码时尽量透传色彩 profile。
fn decode_normalized(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<(DynamicImage, Orientation, Option<Vec<u8>>), String> {
    let reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut decoder = reader
        .into_decoder()
        .map_err(|err| format!("图片解码失败：{err}"))?;
    let orientation = decoder
        .orientation()
        .map_err(|err| format!("读取图片方向失败：{err}"))?;
    let icc = decoder
        .icc_profile()
        .map_err(|err| format!("读取 ICC 色彩 profile 失败：{err}"))?;
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|err| format!("图片解码失败：{err}"))?;
    img.apply_orientation(orientation);
    Ok((img, orientation, icc))
}

fn sanitize_stem(input: &str) -> String {
    sanitize_stem_with(input, "image")
}

fn sanitize_stem_with(input: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() && out.len() < 60 {
                out.push('-');
            }
            pending_dash = false;
            if out.len() < 60 {
                out.push(ch.to_ascii_lowercase());
            }
        } else {
            pending_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn sanitize_relative_path(input: &str) -> Option<PathBuf> {
    if input.is_empty() || input.starts_with('/') || input.contains('\\') {
        return None;
    }
    let mut out = PathBuf::new();
    for segment in input.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains(':')
            || segment.contains('\\')
        {
            return None;
        }
        out.push(segment);
    }
    Some(out)
}

/// 受控文档类型扩展名（小写）→ MIME；返回 None 表示非受控文档类型。
fn document_mime(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => Some("application/pdf"),
        "txt" => Some("text/plain"),
        "csv" => Some("text/csv"),
        "doc" => Some("application/msword"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xls" => Some("application/vnd.ms-excel"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "ppt" => Some("application/vnd.ms-powerpoint"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "zip" => Some("application/zip"),
        _ => None,
    }
}

fn ext_of(filename: &str) -> &str {
    filename.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

/// 受控文档文件头魔数签名（小写扩展名）。
const OLE2_SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// 校验文档文件头魔数与扩展名一致；txt/csv 纯文本仅拒绝二进制（含 NUL 或非 UTF-8）。
/// 不符时返回错误说明，落盘前前置拒绝。OOXML（docx/xlsx/pptx）与 zip 同属 PK 容器，不细分内部类型。
fn document_signature_check(ext: &str, bytes: &[u8]) -> Result<(), String> {
    let ext = ext.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => {
            if bytes.starts_with(b"%PDF-") {
                Ok(())
            } else {
                Err("文件不是有效的 PDF（文件头与扩展名不符）".to_string())
            }
        }
        "zip" | "docx" | "xlsx" | "pptx" => {
            let is_pk = bytes.len() >= 3
                && bytes[0] == 0x50
                && bytes[1] == 0x4B
                && matches!(bytes[2], 0x03 | 0x05 | 0x07);
            if is_pk {
                Ok(())
            } else {
                Err("文件不是有效的压缩包文档（文件头与扩展名不符）".to_string())
            }
        }
        "doc" | "xls" | "ppt" => {
            if bytes.starts_with(&OLE2_SIGNATURE) {
                Ok(())
            } else {
                Err("文件不是有效的旧版 Office 文档（文件头与扩展名不符）".to_string())
            }
        }
        "txt" | "csv" => {
            if bytes.contains(&0u8) {
                Err("文本类型文件包含二进制数据".to_string())
            } else if std::str::from_utf8(bytes).is_err() {
                Err("文本类型文件不是有效的 UTF-8 文本".to_string())
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn mime_for_extension(path: &str) -> &'static str {
    let ext = ext_of(path).to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => document_mime(&ext).unwrap_or("application/octet-stream"),
    }
}

/// 把转正后的图按原 MIME 重编码到内存字节。
/// 方向非平凡时用于写回原图；从像素重新编码，天然不再携带原 EXIF 方向标记。
/// 元数据保留口径：ICC 色彩 profile 在 PNG/JPEG/WebP 上尽量透传；GIF 编码器不支持
/// 写回 ICC，丢弃 profile；EXIF/XMP 其他标签、注释与内嵌缩略图不保留。
/// 降级限制：GIF 动画只保留静态首帧；WebP 仅无损 VP8L；JPEG 有损并丢弃 alpha 通道。
fn encode_image(img: &DynamicImage, mime: &str, icc: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    match mime {
        "image/png" => {
            let mut encoder = PngEncoder::new(&mut cursor);
            if let Some(icc) = icc {
                let _ = encoder.set_icc_profile(icc.to_vec());
            }
            img.write_with_encoder(encoder)
                .map_err(|err| format!("原图重编码失败：{err}"))?;
        }
        "image/jpeg" => {
            let mut encoder = JpegEncoder::new(&mut cursor);
            if let Some(icc) = icc {
                let _ = encoder.set_icc_profile(icc.to_vec());
            }
            img.write_with_encoder(encoder)
                .map_err(|err| format!("原图重编码失败：{err}"))?;
        }
        "image/gif" => {
            // GIF 编码器不支持写回 ICC，profile 在此丢弃。
            img.write_to(&mut cursor, ImageFormat::Gif)
                .map_err(|err| format!("原图重编码失败：{err}"))?;
        }
        "image/webp" => {
            let mut encoder = WebPEncoder::new_lossless(&mut cursor);
            if let Some(icc) = icc {
                let _ = encoder.set_icc_profile(icc.to_vec());
            }
            img.write_with_encoder(encoder)
                .map_err(|err| format!("原图重编码失败：{err}"))?;
        }
        _ => return Err(format!("不支持的原图重编码格式：{mime}")),
    };
    Ok(cursor.into_inner())
}

/// 派生档输出格式：WebP 原图按 WP 缺省生成 JPEG 派生图（浏览器兼容），其余沿用原扩展名与 MIME。
#[derive(Clone, Copy, Debug)]
struct DerivedOutput<'a> {
    base: &'a str,
    ext: &'a str,
    mime_type: &'a str,
}

impl<'a> DerivedOutput<'a> {
    fn ext_and_mime(&self) -> (&'a str, &'a str) {
        if self.mime_type == "image/webp" {
            ("jpg", "image/jpeg")
        } else {
            (self.ext, self.mime_type)
        }
    }
}

/// 复刻 `image_resize_dimensions()` 的裁剪分支：目标框只是上界，原图某边小于目标时
/// 只裁剪较大的那一边（如 600×300 请求 400×400 → 400×300，200×120 请求 150×150 → 150×120），
/// 不是一律裁成目标方块；锚点固定 center。裁剪结果与原图尺寸几乎相同时不生成。
fn crop_to_target(img: &DynamicImage, dest_w: u32, dest_h: u32) -> Option<DynamicImage> {
    let orig_w = img.width();
    let orig_h = img.height();
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let new_w = dest_w.min(orig_w);
    let new_h = dest_h.min(orig_h);
    if new_w == 0 || new_h == 0 {
        return None;
    }
    if new_w == orig_w && new_h == orig_h {
        return None;
    }
    let size_ratio = (new_w as f64 / orig_w as f64).max(new_h as f64 / orig_h as f64);
    if !size_ratio.is_finite() || size_ratio <= 0.0 {
        return None;
    }
    let crop_w = ((new_w as f64 / size_ratio).round() as u32).min(orig_w);
    let crop_h = ((new_h as f64 / size_ratio).round() as u32).min(orig_h);
    if crop_w == 0 || crop_h == 0 {
        return None;
    }
    let sx = (orig_w - crop_w) / 2;
    let sy = (orig_h - crop_h) / 2;
    let cropped = img.crop_imm(sx, sy, crop_w, crop_h);
    Some(cropped.resize_exact(new_w, new_h, image::imageops::FilterType::Lanczos3))
}

/// 按 WP `image_resize_dimensions()` / `WP_Image_Editor::resize()` 口径生成一档派生图：
/// - `crop = true`（thumbnail）：中心裁剪，目标框为上界（见 `crop_to_target`）；
/// - `crop = false`：等比缩到 (宽, 高) 边界内，高为 0 表示不限高（只限宽）；
/// - 目标不小于原图（无需缩小）时返回 `None`，不放大、不留空档文件。
fn build_derived_size(
    img: &DynamicImage,
    spec: (&'static str, u32, u32, bool),
    output: DerivedOutput<'_>,
    icc: Option<&[u8]>,
) -> Result<Option<(AttachmentImageSize, Vec<u8>)>, String> {
    let (_, max_w, max_h, crop) = spec;
    let resized = if crop && max_w > 0 && max_h > 0 {
        match crop_to_target(img, max_w, max_h) {
            Some(resized) => resized,
            None => return Ok(None),
        }
    } else {
        if max_w == 0 && max_h == 0 {
            return Ok(None);
        }
        let box_w = if max_w == 0 { u32::MAX } else { max_w };
        let box_h = if max_h == 0 { u32::MAX } else { max_h };
        if img.width() <= box_w && img.height() <= box_h {
            return Ok(None);
        }
        img.resize(box_w, box_h, image::imageops::FilterType::Lanczos3)
    };
    let width = resized.width();
    let height = resized.height();
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let (out_ext, out_mime) = output.ext_and_mime();
    let name = format!("{}-{}x{}.{}", output.base, width, height, out_ext);
    let bytes = encode_derived(&resized, out_mime, icc)?;
    Ok(Some((
        AttachmentImageSize {
            file: name,
            width,
            height,
            mime_type: out_mime.to_string(),
        },
        bytes,
    )))
}

/// 一次性算出全部注册尺寸的派生档（尺寸名 + 元数据 + 待写字节），上传与旋转两条链路共用。
fn build_subsizes(
    img: &DynamicImage,
    derived_sizes: &DerivedSizes,
    output: DerivedOutput<'_>,
    icc: Option<&[u8]>,
) -> Result<Vec<(String, AttachmentImageSize, Vec<u8>)>, String> {
    let mut planned = Vec::new();
    for spec in derived_sizes.registered() {
        if let Some((size, bytes)) = build_derived_size(img, spec, output, icc)? {
            planned.push((spec.0.to_string(), size, bytes));
        }
    }
    Ok(planned)
}

/// JPEG 派生档先转 RGB8（image 的 JPEG 编码器不接受 alpha），其余沿用 `encode_image`。
/// GIF 保持静态首帧；WebP 仍无损 VP8L。
fn encode_derived(img: &DynamicImage, mime: &str, icc: Option<&[u8]>) -> Result<Vec<u8>, String> {
    if mime == "image/jpeg" {
        let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
        return encode_image(&rgb, mime, icc);
    }
    encode_image(img, mime, icc)
}

async fn store_media(
    upload_dir: &FsPath,
    original_filename: &str,
    bytes: &[u8],
    allowed: &[String],
    sizes: DerivedSizes,
) -> Result<StoredMedia, String> {
    if bytes.is_empty() {
        return Err("上传文件为空".to_string());
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(format!(
            "文件超过大小上限（最大 {} MB）",
            MAX_UPLOAD_BYTES / 1024 / 1024
        ));
    }

    let ext = ext_of(original_filename);
    if !ext_allowed(ext, allowed) {
        return Err(format!("文件类型 .{ext} 不在允许上传的类型清单内"));
    }

    if let Some(doc_mime) = document_mime(ext) {
        store_document(upload_dir, original_filename, ext, doc_mime, bytes).await
    } else {
        store_image(upload_dir, original_filename, bytes, sizes).await
    }
}

fn ext_allowed(ext: &str, allowed: &[String]) -> bool {
    let ext = ext.to_ascii_lowercase();
    allowed.iter().any(|item| item == &ext)
}

async fn store_image(
    upload_dir: &FsPath,
    original_filename: &str,
    bytes: &[u8],
    derived_sizes: DerivedSizes,
) -> Result<StoredMedia, String> {
    let (format, mime_type, ext) = detect_image_type(bytes)?;
    let (img, orientation, icc) = decode_normalized(bytes, format)?;
    let width = img.width();
    let height = img.height();
    if width == 0 || height == 0 {
        return Err("图片尺寸无效".to_string());
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(format!(
            "图片尺寸过大（单边最大 {} 像素）",
            MAX_IMAGE_DIMENSION
        ));
    }

    let original_stem = FsPath::new(original_filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let stem = sanitize_stem(original_stem);
    let year_month = chrono::Local::now().format("%Y/%m").to_string();
    let target_dir = upload_dir.join(&year_month);
    tokio::fs::create_dir_all(&target_dir)
        .await
        .map_err(|err| format!("创建上传目录失败：{err}"))?;

    let mut base = stem.clone();
    let mut suffix = 1u32;
    let mut original_abs = target_dir.join(format!("{base}.{ext}"));
    while original_abs.exists() {
        suffix += 1;
        base = format!("{stem}-{suffix}");
        original_abs = target_dir.join(format!("{base}.{ext}"));
    }
    let original_file = format!("{base}.{ext}");

    // G-29：上传字节原样落盘，不就地重编码、不覆盖；转正/缩小另存为 `-rotated` / `-scaled`。
    if let Err(err) = tokio::fs::write(&original_abs, bytes).await {
        return Err(format!("写入上传文件失败：{err}"));
    }

    let rotated = orientation != Orientation::NoTransforms;
    let scale_down = width > BIG_IMAGE_SIZE_THRESHOLD || height > BIG_IMAGE_SIZE_THRESHOLD;
    let (full_img, full_name, full_bytes) = if rotated || scale_down {
        let display = if scale_down {
            img.resize(
                BIG_IMAGE_SIZE_THRESHOLD,
                BIG_IMAGE_SIZE_THRESHOLD,
                image::imageops::FilterType::Lanczos3,
            )
        } else {
            img.clone()
        };
        let data = encode_image(&display, mime_type, icc.as_deref())?;
        let suffix = if scale_down { "scaled" } else { "rotated" };
        let name = format!("{base}-{suffix}.{ext}");
        (display, name, data)
    } else {
        (img.clone(), original_file.clone(), bytes.to_vec())
    };

    let mut preserved: Vec<PathBuf> = Vec::new();
    let mut full_abs = original_abs.clone();
    if full_name != original_file {
        full_abs = target_dir.join(&full_name);
        if let Err(err) = tokio::fs::write(&full_abs, &full_bytes).await {
            let _ = tokio::fs::remove_file(&original_abs).await;
            return Err(format!("写入缩放/转正后的原图失败：{err}"));
        }
        preserved.push(original_abs.clone());
    }

    // 派生档一律从全分辨率（已按 EXIF 转正）的原图生成，与 WP `_wp_make_subsizes( $sizes, $file )` 同口径。
    let output = DerivedOutput {
        base: &base,
        ext,
        mime_type,
    };
    let planned = match build_subsizes(&img, &derived_sizes, output, icc.as_deref()) {
        Ok(planned) => planned,
        Err(err) => {
            let _ = tokio::fs::remove_file(&full_abs).await;
            let _ = tokio::fs::remove_file(&original_abs).await;
            return Err(err);
        }
    };

    let mut sizes = BTreeMap::new();
    let mut derived = Vec::new();
    for (label, size, data) in planned {
        let path = target_dir.join(&size.file);
        if let Err(err) = tokio::fs::write(&path, &data).await {
            for prior in derived.iter().chain(preserved.iter()) {
                let _ = tokio::fs::remove_file(prior).await;
            }
            let _ = tokio::fs::remove_file(&full_abs).await;
            return Err(format!("写入派生图失败：{err}"));
        }
        sizes.insert(label, size);
        derived.push(path);
    }

    let relative_file = join_relative(&year_month, &full_name);
    let metadata = AttachmentMetadata {
        file: relative_file.clone(),
        width: full_img.width(),
        height: full_img.height(),
        filesize: full_bytes.len() as u64,
        sizes,
        original_image: (full_name != original_file).then(|| original_file.clone()),
        image_meta: rotated.then_some(AttachmentImageMeta {
            orientation: Some(1),
        }),
    };

    Ok(StoredMedia {
        base,
        file_path: relative_file,
        mime_type,
        metadata,
        file_abs: full_abs,
        derived,
        preserved,
    })
}

/// 受控文档旁路：不解码图片、不生成宽高与派生档，仅按扩展名落库记录与原文件。
async fn store_document(
    upload_dir: &FsPath,
    original_filename: &str,
    ext: &str,
    mime_type: &'static str,
    bytes: &[u8],
) -> Result<StoredMedia, String> {
    document_signature_check(ext, bytes)?;
    let original_stem = FsPath::new(original_filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let stem = sanitize_stem_with(original_stem, "document");
    let year_month = chrono::Local::now().format("%Y/%m").to_string();
    let target_dir = upload_dir.join(&year_month);
    tokio::fs::create_dir_all(&target_dir)
        .await
        .map_err(|err| format!("创建上传目录失败：{err}"))?;

    let mut base = stem.clone();
    let mut suffix = 1u32;
    let mut file_abs = target_dir.join(format!("{base}.{ext}"));
    while file_abs.exists() {
        suffix += 1;
        base = format!("{stem}-{suffix}");
        file_abs = target_dir.join(format!("{base}.{ext}"));
    }

    let relative_file = format!("{year_month}/{base}.{ext}");
    if let Err(err) = tokio::fs::write(&file_abs, bytes).await {
        return Err(format!("写入上传文件失败：{err}"));
    }

    let metadata = AttachmentMetadata {
        file: relative_file.clone(),
        width: 0,
        height: 0,
        filesize: bytes.len() as u64,
        sizes: BTreeMap::new(),
        original_image: None,
        image_meta: None,
    };

    Ok(StoredMedia {
        base,
        file_path: relative_file,
        mime_type,
        metadata,
        file_abs,
        derived: Vec::new(),
        preserved: Vec::new(),
    })
}

async fn process_upload(
    state: &AppState,
    user_id: i64,
    mut multipart: Multipart,
) -> Result<(i64, MediaItem), UploadFailure> {
    let mut original_filename = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut title_input = String::new();
    let mut alt = String::new();
    let mut parent_id_input = String::new();

    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let field_name = field.name().unwrap_or("").to_string();
                match field_name.as_str() {
                    "file" => {
                        if let Some(file_name) = field.file_name() {
                            original_filename = file_name.to_string();
                        }
                        match field.bytes().await {
                            Ok(data) => file_bytes = Some(data.to_vec()),
                            Err(err) => {
                                return Err(UploadFailure::bad_request(format!(
                                    "读取上传文件失败：{err}"
                                )));
                            }
                        }
                    }
                    "title" => {
                        title_input = field.text().await.unwrap_or_default();
                    }
                    "alt" => {
                        alt = field.text().await.unwrap_or_default();
                    }
                    "parent_id" => {
                        parent_id_input = field.text().await.unwrap_or_default();
                    }
                    _ => {}
                }
            }
            Ok(None) => break,
            Err(err) => {
                return Err(UploadFailure::bad_request(format!(
                    "上传表单解析失败：{err}"
                )));
            }
        }
    }

    let Some(bytes) = file_bytes else {
        return Err(UploadFailure::bad_request("请选择要上传的图片文件"));
    };

    let options = state
        .repo
        .site_options()
        .await
        .map_err(|err| UploadFailure::internal(format!("读取站点设置失败：{err}")))?;
    let mut allowed: Vec<String> = options
        .allowed_upload_mimes
        .split(',')
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect();
    if allowed.is_empty() {
        allowed = crate::models::DEFAULT_ALLOWED_UPLOAD_MIMES
            .split(',')
            .map(|s| s.to_string())
            .collect();
    }

    let original_stem = FsPath::new(&original_filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let derived_sizes = DerivedSizes::from_options(&options);
    let stored = store_media(
        &state.upload_dir,
        &original_filename,
        &bytes,
        &allowed,
        derived_sizes,
    )
    .await
    .map_err(UploadFailure::bad_request)?;

    let title = if title_input.trim().is_empty() {
        if original_stem.is_empty() {
            stored.base.clone()
        } else {
            original_stem
        }
    } else {
        title_input.trim().to_string()
    };
    let metadata_json = serde_json::to_string(&stored.metadata)
        .map_err(|err| UploadFailure::internal(format!("序列化附件元数据失败：{err}")))?;
    let parent_id = parent_id_input.trim().parse::<i64>().unwrap_or(0).max(0);
    let request = AttachmentWriteRequest {
        author_id: user_id,
        title,
        slug: stored.base.clone(),
        mime_type: stored.mime_type.to_string(),
        parent_id,
        file_path: stored.file_path.clone(),
        alt: alt.trim().to_string(),
        metadata_json,
    };

    match state.repo.create_attachment(&request).await {
        Ok(id) => {
            let item = media_item_from_stored(id, &request, &stored);
            Ok((id, item))
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&stored.file_abs).await;
            for derived in &stored.derived {
                let _ = tokio::fs::remove_file(derived).await;
            }
            for preserved in &stored.preserved {
                let _ = tokio::fs::remove_file(preserved).await;
            }
            error!(error = %err, "保存附件记录失败");
            match err {
                RepoError::InvalidInput(message) => Err(UploadFailure::bad_request(message)),
                RepoError::NotFound(message) => Err(UploadFailure::bad_request(message)),
                RepoError::Conflict(message) => Err(UploadFailure::conflict(message)),
                RepoError::Internal(_) => Err(UploadFailure::internal("保存附件记录失败")),
            }
        }
    }
}

fn media_paging(query: &MediaQuery) -> (i64, i64, i64) {
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1) * MEDIA_PER_PAGE;
    (page, MEDIA_PER_PAGE, offset)
}

pub async fn admin_media_page(
    State(state): State<AppState>,
    Query(query): Query<MediaQuery>,
) -> Response {
    let keyword = query.q.as_deref();
    let (page, per_page, offset) = media_paging(&query);
    let total = match state.repo.count_attachments(keyword).await {
        Ok(total) => total,
        Err(err) => {
            error!(error = %err, "读取媒体库总数失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_media_page(
                    &[],
                    Some("读取媒体库失败"),
                    keyword,
                    1,
                    1,
                )),
            )
                .into_response();
        }
    };
    match state.repo.list_attachments(keyword, per_page, offset).await {
        Ok(records) => {
            let items: Vec<MediaItem> = records.iter().map(media_item_from_record).collect();
            let total_pages = (total + per_page - 1) / per_page.max(1);
            // WP `WP_List_Table::set_pagination_args()`：页越界时 302 回末页（保留关键词）。
            let suffix = match keyword.map(str::trim) {
                Some(value) if !value.is_empty() => {
                    format!("&q={}", crate::util::url_encode(value))
                }
                _ => String::new(),
            };
            if let Some(location) = crate::util::admin_paged_overflow_location(
                "/admin/media",
                page,
                total_pages,
                &suffix,
            ) {
                let mut response = StatusCode::FOUND.into_response();
                if let Ok(value) = HeaderValue::from_str(&location) {
                    response.headers_mut().insert(header::LOCATION, value);
                }
                return response;
            }
            Html(render_media_page(&items, None, keyword, page, total_pages)).into_response()
        }
        Err(err) => {
            error!(error = %err, "读取媒体库失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(render_media_page(
                    &[],
                    Some("读取媒体库失败"),
                    keyword,
                    1,
                    1,
                )),
            )
                .into_response()
        }
    }
}

pub async fn admin_media_upload(
    State(state): State<AppState>,
    Extension(user): Extension<AdminUser>,
    multipart: Multipart,
) -> Response {
    match process_upload(&state, user.id, multipart).await {
        Ok(_) => Redirect::to("/admin/media").into_response(),
        Err(failure) => render_upload_error(failure.status, &failure.message),
    }
}

pub async fn api_admin_media_list(
    State(state): State<AppState>,
    Query(query): Query<MediaQuery>,
) -> Response {
    let keyword = query.q.as_deref();
    let (page, per_page, offset) = media_paging(&query);
    let total = match state.repo.count_attachments(keyword).await {
        Ok(total) => total,
        Err(err) => {
            error!(error = %err, "读取媒体列表总数失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器读取媒体数据失败" })),
            )
                .into_response();
        }
    };
    match state.repo.list_attachments(keyword, per_page, offset).await {
        Ok(records) => {
            let items: Vec<MediaItem> = records.iter().map(media_item_from_record).collect();
            let total_pages = (total + per_page - 1) / per_page.max(1);
            Json(serde_json::json!({
                "count": items.len(),
                "total": total,
                "page": page,
                "per_page": per_page,
                "total_pages": total_pages,
                "items": items,
            }))
            .into_response()
        }
        Err(err) => {
            error!(error = %err, "读取媒体列表失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器读取媒体数据失败" })),
            )
                .into_response()
        }
    }
}

pub async fn api_admin_media_delete(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let target = match state.repo.attachment_record_by_id(id).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "未找到附件" })),
            )
                .into_response();
        }
        Err(err) => {
            error!(error = %err, "删除附件前读取记录失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器处理附件失败" })),
            )
                .into_response();
        }
    };

    let others = match state.repo.list_attachments(None, i64::MAX, 0).await {
        Ok(records) => records,
        Err(err) => {
            error!(error = %err, "清点附件引用失败");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器处理附件失败" })),
            )
                .into_response();
        }
    };

    let removable = collect_removable_files(&target, &others);

    match state.repo.delete_attachment(id).await {
        Ok(()) => {
            for rel in removable {
                let Some(rel_path) = sanitize_relative_path(&rel) else {
                    continue;
                };
                let full = state.upload_dir.join(&rel_path);
                match tokio::fs::remove_file(&full).await {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => error!(error = %err, file = %rel, "删除附件物理文件失败"),
                }
            }
            Json(serde_json::json!({ "id": id, "status": "deleted" })).into_response()
        }
        Err(RepoError::NotFound(message)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::Conflict(message)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::InvalidInput(message)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::Internal(err)) => {
            error!(error = %err, "删除附件失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器处理附件失败" })),
            )
                .into_response()
        }
    }
}

pub async fn api_admin_media_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<AttachmentUpdateRequest>,
) -> Response {
    if request.title.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "标题不能为空" })),
        )
            .into_response();
    }
    let request = AttachmentUpdateRequest {
        title: request.title.trim().to_string(),
        alt: request.alt.trim().to_string(),
        parent_id: request.parent_id.max(0),
    };
    match state.repo.update_attachment(id, &request).await {
        Ok(()) => Json(serde_json::json!({ "id": id, "status": "updated" })).into_response(),
        Err(RepoError::NotFound(message)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::Conflict(message)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::InvalidInput(message)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
        Err(RepoError::Internal(err)) => {
            error!(error = %err, "更新附件失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "服务器处理附件失败" })),
            )
                .into_response()
        }
    }
}

pub async fn admin_media_edit_page(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.repo.attachment_record_by_id(id).await {
        Ok(Some(record)) => {
            let metadata = attachment_metadata_from_json(&record.metadata);
            Html(render_media_edit_page(&record, metadata.as_ref())).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Html(
                r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>未找到附件</title>
<body><h1>未找到附件</h1><p><a href="/admin/media">返回媒体库</a></p></body></html>"#,
            ),
        )
            .into_response(),
        Err(err) => {
            error!(error = %err, "读取附件失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("服务器读取附件失败"),
            )
                .into_response()
        }
    }
}

pub async fn admin_media_edit_submit(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let title = form
        .get("title")
        .map(|v| v.trim())
        .unwrap_or_default()
        .to_string();
    if title.is_empty() {
        return render_upload_error(StatusCode::BAD_REQUEST, "标题不能为空");
    }
    let alt = form
        .get("alt")
        .map(|v| v.trim())
        .unwrap_or_default()
        .to_string();
    let parent_id = form
        .get("parent_id")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let request = AttachmentUpdateRequest {
        title,
        alt,
        parent_id,
    };
    match state.repo.update_attachment(id, &request).await {
        Ok(()) => Redirect::to("/admin/media").into_response(),
        Err(RepoError::NotFound(message)) => render_upload_error(StatusCode::NOT_FOUND, &message),
        Err(RepoError::Conflict(message)) => render_upload_error(StatusCode::CONFLICT, &message),
        Err(RepoError::InvalidInput(message)) => {
            render_upload_error(StatusCode::BAD_REQUEST, &message)
        }
        Err(RepoError::Internal(err)) => {
            error!(error = %err, "更新附件失败");
            render_upload_error(StatusCode::INTERNAL_SERVER_ERROR, "保存附件失败")
        }
    }
}

/// 旋转附件原图并重建派生档（G-18「图片编辑」最小口径：只做 90/180/270 旋转，不裁剪）。
///
/// 执行顺序：解码（含 EXIF 方向转正）→ 旋转 → 在内存里编码原图与三档派生 → 全部成功后才落盘，
/// 避免半途失败留下半套文件；落盘后删除旋转前存在、旋转后不再需要的派生文件
/// （同名派生档由写入直接覆盖）。
async fn rotate_attachment_image(
    upload_dir: &FsPath,
    record: &AttachmentRecord,
    degrees: u32,
    derived_sizes: DerivedSizes,
) -> Result<AttachmentMetadata, String> {
    let mime = record.mime_type.as_str();
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Err("该附件不是可旋转的位图（仅支持 PNG、JPEG、GIF、WebP）".to_string());
    }
    let Some(relative) = sanitize_relative_path(&record.file_path) else {
        return Err("附件文件路径非法，已停止旋转".to_string());
    };
    let Some(metadata) = attachment_metadata_from_json(&record.metadata) else {
        return Err("附件缺少图片元数据（宽高未知），无法旋转".to_string());
    };
    let file_abs = upload_dir.join(&relative);
    let bytes = tokio::fs::read(&file_abs)
        .await
        .map_err(|err| format!("读取原图失败：{err}"))?;
    let (format, detected_mime, ext) = detect_image_type(&bytes)?;
    if detected_mime != mime {
        return Err(format!(
            "附件类型记录（{mime}）与文件实际格式（{detected_mime}）不一致，已停止旋转"
        ));
    }
    let (img, _, icc) = decode_normalized(&bytes, format)?;
    let rotated = rotate_image(&img, degrees).ok_or_else(|| "不支持的旋转角度".to_string())?;
    let width = rotated.width();
    let height = rotated.height();
    if width == 0 || height == 0 {
        return Err("旋转后图片尺寸无效".to_string());
    }
    // 重编码会丢掉原 EXIF/XMP，方向按像素落定；ICC profile 尽量透传（与上传路径同口径）。
    let encoded = encode_image(&rotated, mime, icc.as_deref())?;
    let filesize = encoded.len() as u64;

    let dir = file_abs
        .parent()
        .map(FsPath::to_path_buf)
        .unwrap_or_else(|| upload_dir.to_path_buf());
    let base = FsPath::new(&record.file_path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("image")
        .to_string();

    // 派生档按上传原件的 stem 命名（去掉 `-scaled` / `-rotated` 后缀），对齐 WP 子尺寸命名口径。
    let base = base
        .strip_suffix("-scaled")
        .or_else(|| base.strip_suffix("-rotated"))
        .unwrap_or(base.as_str())
        .to_string();
    let output = DerivedOutput {
        base: &base,
        ext,
        mime_type: mime,
    };
    let planned = build_subsizes(&rotated, &derived_sizes, output, icc.as_deref())?;
    let mut sizes = BTreeMap::new();
    let mut derived_writes: Vec<(String, Vec<u8>)> = Vec::new();
    for (label, size, data) in planned {
        derived_writes.push((size.file.clone(), data));
        sizes.insert(label, size);
    }

    tokio::fs::write(&file_abs, &encoded)
        .await
        .map_err(|err| format!("写回旋转后的原图失败：{err}"))?;
    for (name, data) in &derived_writes {
        tokio::fs::write(dir.join(name), data)
            .await
            .map_err(|err| format!("写回派生图失败：{err}"))?;
    }
    let kept: HashSet<&str> = sizes.values().map(|size| size.file.as_str()).collect();
    for stale in metadata.sizes.values() {
        if !kept.contains(stale.file.as_str()) {
            let _ = tokio::fs::remove_file(dir.join(&stale.file)).await;
        }
    }

    Ok(AttachmentMetadata {
        file: record.file_path.clone(),
        width,
        height,
        filesize,
        sizes,
        original_image: metadata.original_image.clone(),
        image_meta: Some(AttachmentImageMeta {
            orientation: Some(1),
        }),
    })
}

/// 后台旋转附件（G-18）：`POST /admin/media/{id}/rotate`，表单字段 `degrees`。
/// 成功后回到附件编辑页；非位图、缺元数据、角度非法都按 400 报错。
pub async fn admin_media_rotate(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(degrees) = form
        .get("degrees")
        .and_then(|value| parse_rotation_degrees(value))
    else {
        return render_upload_error(StatusCode::BAD_REQUEST, "旋转角度只支持 90、180、270 度");
    };
    let record = match state.repo.attachment_record_by_id(id).await {
        Ok(Some(record)) => record,
        Ok(None) => return render_upload_error(StatusCode::NOT_FOUND, "未找到附件"),
        Err(err) => {
            error!(error = %err, "读取附件失败");
            return render_upload_error(StatusCode::INTERNAL_SERVER_ERROR, "服务器读取附件失败");
        }
    };
    let derived_sizes = match state.repo.site_options().await {
        Ok(options) => DerivedSizes::from_options(&options),
        Err(err) => {
            error!(error = %err, "读取站点尺寸选项失败，改用默认档");
            DerivedSizes::defaults()
        }
    };
    let metadata =
        match rotate_attachment_image(&state.upload_dir, &record, degrees, derived_sizes).await {
            Ok(metadata) => metadata,
            Err(message) => return render_upload_error(StatusCode::BAD_REQUEST, &message),
        };
    let json = match serde_json::to_string(&metadata) {
        Ok(json) => json,
        Err(err) => {
            error!(error = %err, "附件元数据序列化失败");
            return render_upload_error(StatusCode::INTERNAL_SERVER_ERROR, "保存附件元数据失败");
        }
    };
    if let Err(err) = state.repo.update_attachment_metadata(id, &json).await {
        error!(error = %err, "回写附件元数据失败");
        return render_upload_error(StatusCode::INTERNAL_SERVER_ERROR, "保存附件元数据失败");
    }
    Redirect::to(&format!("/admin/media/{id}/edit")).into_response()
}

pub async fn api_admin_media_upload(
    State(state): State<AppState>,
    Extension(user): Extension<AdminUser>,
    multipart: Multipart,
) -> Response {
    match process_upload(&state, user.id, multipart).await {
        Ok((id, item)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "item": item })),
        )
            .into_response(),
        Err(failure) => {
            if failure.status == StatusCode::INTERNAL_SERVER_ERROR {
                error!(code = failure.code(), "媒体记录保存失败");
            }
            (
                failure.status,
                Json(serde_json::json!({ "error": failure.message })),
            )
                .into_response()
        }
    }
}

pub async fn serve_upload(State(state): State<AppState>, Path(path): Path<String>) -> Response {
    let Some(relative) = sanitize_relative_path(&path) else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let full_path = state.upload_dir.join(&relative);
    match tokio::fs::read(&full_path).await {
        Ok(bytes) => {
            let content_type = mime_for_extension(&path);
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, "public, max-age=31536000"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

fn render_upload_error(status: StatusCode, message: &str) -> Response {
    let html = format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>上传失败</title>
<style>body{{max-width:720px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}.error{{color:#b00}}</style>
<body>
<h1>上传失败</h1>
<p class="error">{message}</p>
<p><a href="/admin/media">返回媒体库</a></p>
</body></html>"#,
        message = html_escape(message)
    );
    (status, Html(html)).into_response()
}

fn format_file_size(size: Option<u64>) -> String {
    match size {
        Some(bytes) if bytes >= 1024 * 1024 => format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0),
        Some(bytes) if bytes >= 1024 => format!("{:.1} KB", bytes as f64 / 1024.0),
        Some(bytes) => format!("{bytes} B"),
        None => "—".to_string(),
    }
}

/// 附件编辑页（G-18 增补）：除标题/替代文本/归属外，展示图片尺寸与派生档，
/// 并提供 90/180/270 旋转入口与前台附件页链接。
fn render_media_edit_page(
    record: &AttachmentRecord,
    metadata: Option<&AttachmentMetadata>,
) -> String {
    let title = html_escape(&record.title);
    let alt = html_escape(&record.alt);
    let parent_id = record.parent_id;
    let file = html_escape(&record.file_path);
    let is_image = record.mime_type.starts_with("image/");
    let badge = if is_image {
        String::new()
    } else {
        type_badge(&record.file_path, &record.mime_type)
    };
    let detail = match metadata {
        Some(metadata) => {
            let mut size_items: Vec<String> = metadata
                .sizes
                .iter()
                .map(|(label, size)| {
                    format!(
                        "<li>{label}：{width} × {height} 像素（{file}）</li>",
                        label = html_escape(label),
                        width = size.width,
                        height = size.height,
                        file = html_escape(&size.file),
                    )
                })
                .collect();
            if size_items.is_empty() {
                size_items.push("<li>没有派生档（原图未超过任何尺寸档边界）</li>".to_string());
            }
            let original = match metadata.original_image.as_deref() {
                Some(name) => format!(
                    r#"<p class="meta">原图保留：{name}（full 图按 WP 口径另存为 `-scaled` / `-rotated`）</p>"#,
                    name = html_escape(name)
                ),
                None => String::new(),
            };
            format!(
                r#"<p class="meta">尺寸：{width} × {height} 像素 · 文件大小：{filesize}</p>
{original}
<ul class="sizes">{sizes}</ul>"#,
                width = metadata.width,
                height = metadata.height,
                filesize = format_file_size(Some(metadata.filesize)),
                original = original,
                sizes = size_items.join(""),
            )
        }
        None => String::new(),
    };
    let rotate_block = if is_image {
        let button = |degrees: u32, label: &str| {
            format!(
                r#"<form method="post" action="/admin/media/{id}/rotate" style="display:inline-block;margin-right:8px"><input type="hidden" name="degrees" value="{degrees}"><button type="submit">{label}</button></form>"#,
                id = record.id,
                degrees = degrees,
                label = label,
            )
        };
        format!(
            r#"<div class="rotate"><p class="meta">图片编辑：旋转会重编码原图并重建派生档（不裁剪）。</p>{rotate90}{rotate180}{rotate270}</div>"#,
            rotate90 = button(90, "顺时针 90°"),
            rotate180 = button(180, "180°"),
            rotate270 = button(270, "顺时针 270°"),
        )
    } else {
        String::new()
    };
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>编辑附件</title>
<style>body{{max-width:720px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}label{{display:block;margin:12px 0}}input[type=text],input[type=number]{{width:100%}}.meta{{color:#666;font-size:14px}}.sizes{{color:#666;font-size:14px;padding-left:20px}}.rotate{{margin:16px 0;padding-top:8px;border-top:1px solid #e2e8f0}}.type-badge{{display:inline-block;padding:2px 8px;border:1px solid #cbd5e1;border-radius:6px;background:#f1f5f9;color:#334155;font-size:12px;letter-spacing:.03em}}</style>
<body>
<h1>编辑附件</h1>
<p class="meta">{badge} 文件：{file}（{mime}） · <a href="/attachment/{id}">查看前台附件页</a></p>
{detail}
{rotate}
<form method="post" action="/admin/media/{id}/edit">
  <label>标题 <input type="text" name="title" value="{title}" required></label>
  <label>替代文本 <input type="text" name="alt" value="{alt}"></label>
  <label>归属文章 ID <input type="number" name="parent_id" min="0" value="{parent_id}" placeholder="留空或 0 表示无归属"></label>
  <button type="submit">保存修改</button>
  <a href="/admin/media" style="margin-left:12px">取消</a>
</form>
</body></html>"#,
        badge = badge,
        file = file,
        mime = html_escape(&record.mime_type),
        id = record.id,
        detail = detail,
        rotate = rotate_block,
        title = title,
        alt = alt,
        parent_id = parent_id,
    )
}

/// 前台附件详情页（G-18）：原图 + 派生档 `srcset` + 元信息 + 归属文章。
/// 非图片附件不输出 `img`，只给文件直链；没有派生档时退回单张 `src`。
pub fn render_attachment_page(
    record: &AttachmentRecord,
    metadata: Option<&AttachmentMetadata>,
    options: &SiteOptions,
    parent: Option<(&str, String)>,
) -> String {
    let title = html_escape(&record.title);
    let file = html_escape(&upload_url(&record.file_path));
    let alt = html_escape(if record.alt.trim().is_empty() {
        &record.title
    } else {
        &record.alt
    });
    let is_image = record.mime_type.starts_with("image/");
    let srcset_attr = match metadata {
        Some(metadata) => match srcset_from_metadata(metadata) {
            Some(srcset) => format!(
                r#" srcset="{}" sizes="{}""#,
                html_escape(&srcset),
                html_escape(&sizes_attr(metadata))
            ),
            None => String::new(),
        },
        None => String::new(),
    };
    let media_block = if is_image {
        format!(r#"<figure><img src="{file}" alt="{alt}"{srcset_attr}></figure>"#)
    } else {
        format!(r#"<p><a href="{file}">下载 / 查看附件文件</a></p>"#)
    };
    let size_line = match metadata {
        Some(metadata) => format!(
            r#"<p class="meta">尺寸：{width} × {height} 像素 · 文件大小：{filesize}</p>"#,
            width = metadata.width,
            height = metadata.height,
            filesize = format_file_size(Some(metadata.filesize)),
        ),
        None => String::new(),
    };
    let parent_line = match parent {
        Some((parent_title, parent_url)) => format!(
            r#"<p>归属文章：<a href="{}">{}</a></p>"#,
            html_escape(&parent_url),
            html_escape(parent_title)
        ),
        None => String::new(),
    };
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>{title} – {site}</title>
<style>body{{max-width:860px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}figure{{margin:16px 0}}img{{max-width:100%;height:auto}}.meta{{color:#666;font-size:14px}}</style>
<body>
<p class="meta"><a href="/">首页</a> · 附件 ID {id} · {mime}</p>
<h1>{title}</h1>
{media}
{size_line}
{parent_line}
<p class="meta"><a href="/admin/media/{id}/edit">在后台编辑此附件</a></p>
</body></html>"#,
        title = title,
        site = html_escape(&options.title),
        id = record.id,
        mime = html_escape(&record.mime_type),
        media = media_block,
        size_line = size_line,
        parent_line = parent_line,
    )
}

fn render_media_page(
    items: &[MediaItem],
    error: Option<&str>,
    keyword: Option<&str>,
    page: i64,
    total_pages: i64,
) -> String {
    let error_html = match error {
        Some(message) => format!(
            "<p class=\"error\" style=\"color:#b00\">{}</p>",
            html_escape(message)
        ),
        None => String::new(),
    };
    let keyword_escaped = html_escape(keyword.unwrap_or(""));
    let pagination = crate::util::render_pagination(
        page,
        total_pages,
        keyword.unwrap_or(""),
        "/admin/media",
        "q",
    );

    let rows: Vec<String> = items
        .iter()
        .map(|item| {
            let preview_src = item.thumbnail_url.as_deref().unwrap_or(&item.url);
            let preview = if item.mime_type.starts_with("image/") {
                if preview_src.is_empty() {
                    "—".to_string()
                } else {
                    format!(
                        r#"<a href="{url}" target="_blank" rel="noopener"><img src="{src}" alt="{alt}" style="max-width:120px;max-height:120px"></a>"#,
                        url = html_escape(&item.url),
                        src = html_escape(preview_src),
                        alt = html_escape(&item.alt),
                    )
                }
            } else {
                // 受控文档不生成缩略图，以类型徽章占位，不渲染 <img>。
                type_badge(&item.file_path, &item.mime_type)
            };
            let dimensions = match (item.width, item.height) {
                (Some(width), Some(height)) => format!("{width} × {height}"),
                _ => "—".to_string(),
            };
            let thumbnail_note = match (&item.thumbnail_file, item.thumbnail_width, item.thumbnail_height) {
                (Some(file), Some(w), Some(h)) => format!(
                    "<br><small>缩略图：{} ({}×{})</small>",
                    html_escape(file),
                    w,
                    h
                ),
                _ => String::new(),
            };
            let action = format!(
                r#"<a href="/admin/media/{id}/edit">编辑</a> <form method="post" action="/admin/api/media/{id}/delete" style="display:inline" onsubmit="return confirm('确认删除该附件？')">
<button type="submit">删除</button></form>"#,
                id = item.id,
            );
            let parent = if item.parent_id > 0 {
                format!(
                    r#"<a href="/admin/posts/{id}/edit">文章 {id}</a>"#,
                    id = item.parent_id
                )
            } else {
                "—".to_string()
            };
            format!(
                r#"<tr>
<td>{preview}</td>
<td>{id}</td>
<td>{title}</td>
<td>{mime}</td>
<td>{parent}</td>
<td><code>{file}</code>{thumbnail_note}</td>
<td>{dimensions}<br><small>{size}</small></td>
<td>{alt}</td>
<td>{date}</td>
<td>{action}</td>
</tr>"#,
                preview = preview,
                id = item.id,
                title = html_escape(&item.title),
                mime = html_escape(&item.mime_type),
                parent = parent,
                file = html_escape(&item.file_path),
                thumbnail_note = thumbnail_note,
                dimensions = dimensions,
                size = html_escape(&format_file_size(item.filesize)),
                alt = html_escape(&item.alt),
                date = html_escape(&item.date),
                action = action,
            )
        })
        .collect();
    let rows_html = if rows.is_empty() {
        "<tr><td colspan=\"10\">暂无附件。</td></tr>".to_string()
    } else {
        rows.join("\n")
    };

    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>媒体库后台</title>
<style>body{{max-width:1100px;margin:32px auto;padding:0 16px;font-family:system-ui,sans-serif}}table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #eee;padding:10px;text-align:left;vertical-align:top}}form.upload{{margin:16px 0 24px;padding:16px;border:1px solid #ddd;border-radius:6px}}form.upload label{{display:inline-block;margin-right:16px}}.type-badge{{display:inline-block;padding:2px 8px;border:1px solid #cbd5e1;border-radius:6px;background:#f1f5f9;color:#334155;font-size:12px;letter-spacing:.03em}}</style>
<body>
<h1>媒体库后台</h1>
{error_html}
<form class="upload" method="post" action="/admin/media/upload" enctype="multipart/form-data">
  <label>文件 <input type="file" name="file" accept="image/png,image/jpeg,image/gif,image/webp,.pdf,.txt,.csv,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.zip" required></label>
  <label>标题 <input name="title" placeholder="默认使用文件名"></label>
  <label>替代文本 <input name="alt"></label>
  <label>归属文章 ID <input name="parent_id" type="number" min="0" placeholder="留空则无归属"></label>
  <button type="submit">上传媒体</button>
  <p><small>支持 PNG、JPEG、GIF、WebP 图片及 PDF、Office 文档、TXT/CSV、ZIP，单文件最大 10 MB；图片大于 150 像素自动生成 thumbnail 缩略图，文档不生成派生尺寸。</small></p>
</form>
<form method="get" action="/admin/media" style="margin:0 0 16px">
  <label>关键词 <input name="q" value="{keyword_escaped}" placeholder="按标题、slug、文件名搜索"></label>
  <button type="submit">筛选</button>
  {reset_link}
</form>
<form method="post" action="/admin/api/maintenance/sweep" style="margin:0 0 16px" onsubmit="return confirm('将永久删除超过保留期的回收站文章与垃圾评论，确认继续？')">
  <button type="submit">立即清理回收站与垃圾评论</button>
  <small>自动清理按 EMPTY_TRASH_DAYS 保留期每小时最多一轮；这里可立即执行一轮。</small>
</form>
<table>
<thead><tr><th>预览</th><th>ID</th><th>标题</th><th>MIME</th><th>归属</th><th>文件</th><th>尺寸 / 大小</th><th>替代文本</th><th>日期</th><th>操作</th></tr></thead>
<tbody>{rows_html}</tbody>
</table>
{pagination}
<p><a href="/admin/posts">文章</a> · <a href="/admin/terms">分类标签</a> · <a href="/admin/media">媒体</a> · <a href="/admin/settings">站点设置</a> · <a href="/">返回前台</a> · <a href="/admin/logout">退出登录</a></p>
</body></html>"#,
        error_html = error_html,
        rows_html = rows_html,
        keyword_escaped = keyword_escaped,
        pagination = pagination,
        reset_link = if keyword_escaped.is_empty() {
            String::new()
        } else {
            r#"<a href="/admin/media" style="margin-left:12px">清除筛选</a>"#.to_string()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use std::io::Cursor;

    #[test]
    fn sanitize_stem_keeps_safe_ascii_and_falls_back() {
        assert_eq!(sanitize_stem("My  Photo (1)"), "my-photo-1");
        assert_eq!(sanitize_stem("测试图片"), "image");
        assert_eq!(sanitize_stem("---"), "image");
        assert_eq!(sanitize_stem("a_b__c"), "a-b-c");
    }

    #[test]
    fn sanitize_relative_path_rejects_traversal() {
        let accepted = [
            "2026/12/a.png",
            "cover-image.png",
            "2026/12/cover-image.png",
        ];
        for path in accepted {
            assert!(
                sanitize_relative_path(path).is_some(),
                "合法相对路径应放行：{path}"
            );
        }

        let rejected = [
            "",
            "..",
            "../secret",
            "a/../b",
            "2026/../../secret",
            "/etc/passwd",
            "2026\\12\\a.png",
            "..\\..\\x",
            "C:secret",
            "./x",
            "2026/./a.png",
            "a:b",
            "secret:data",
        ];
        for path in rejected {
            assert!(
                sanitize_relative_path(path).is_none(),
                "穿越/绝对路径/盘符/反斜杠应被拒绝：{path}"
            );
        }
    }

    #[test]
    fn accepted_upload_path_stays_under_upload_dir() {
        let dir = test_upload_dir("traversal");
        let relative =
            sanitize_relative_path("2026/12/cover-image.png").expect("合法相对路径应放行");
        let full = dir.join(&relative);

        assert!(
            full.components()
                .all(|component| { !matches!(component, std::path::Component::ParentDir) }),
            "拼接后路径不得包含父目录回退段"
        );
        assert!(full.starts_with(&dir), "拼接后路径必须仍位于上传目录内");
    }

    fn attachment_record(id: i64, file_path: &str, metadata: &str) -> AttachmentRecord {
        AttachmentRecord {
            id,
            title: String::new(),
            slug: String::new(),
            mime_type: "image/png".to_string(),
            parent_id: 0,
            file_path: file_path.to_string(),
            alt: String::new(),
            date: String::new(),
            metadata: metadata.to_string(),
        }
    }

    #[test]
    fn removable_files_kept_when_referenced_by_other_attachment() {
        let target_meta = r#"{"width":10,"height":10,"sizes":{"thumbnail":{"file":"a-150x150.png","width":150,"height":150,"mime-type":"image/png"},"medium":{"file":"a-300x300.png","width":300,"height":300,"mime-type":"image/png"}}}"#;
        let target = attachment_record(1, "2026/12/a.png", target_meta);

        // 无其他附件引用：原图与两个派生档均可删。
        let mut free = collect_removable_files(&target, &[]);
        free.sort();
        assert_eq!(
            free,
            vec![
                "2026/12/a-150x150.png".to_string(),
                "2026/12/a-300x300.png".to_string(),
                "2026/12/a.png".to_string(),
            ]
        );

        // 另一附件原图与本附件原图同名 → 原图作为共用文件保留，派生档仍可删。
        let sharing_original = attachment_record(2, "2026/12/a.png", "");
        let removable = collect_removable_files(&target, &[sharing_original]);
        assert!(
            !removable.contains(&"2026/12/a.png".to_string()),
            "共用原图应保留"
        );
        assert!(removable.contains(&"2026/12/a-150x150.png".to_string()));
        assert!(removable.contains(&"2026/12/a-300x300.png".to_string()));

        // 另一附件的派生档引用同一缩略图文件名 → 该缩略图保留，其余可删。
        let shared_thumb_meta = r#"{"sizes":{"thumbnail":{"file":"a-150x150.png","width":150,"height":150,"mime-type":"image/png"}}}"#;
        let sharing_thumb = attachment_record(3, "2026/12/b.png", shared_thumb_meta);
        let removable = collect_removable_files(&target, &[sharing_thumb]);
        assert!(
            !removable.contains(&"2026/12/a-150x150.png".to_string()),
            "共用缩略图应保留"
        );
        assert!(removable.contains(&"2026/12/a.png".to_string()));
        assert!(removable.contains(&"2026/12/a-300x300.png".to_string()));
    }

    fn test_upload_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wp-rust-media-test-{}-{}-{}",
            name,
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("应能创建测试目录");
        dir
    }

    fn default_allowed() -> Vec<String> {
        crate::models::DEFAULT_ALLOWED_UPLOAD_MIMES
            .split(',')
            .map(|s| s.to_string())
            .collect()
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| {
            Rgb([(x * 3 % 256) as u8, (y * 5 % 256) as u8, 128])
        }));
        let mut cursor = Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("测试图片应能编码为 PNG");
        cursor.into_inner()
    }

    #[tokio::test]
    async fn store_media_writes_original_and_thumbnail_metadata() {
        let dir = test_upload_dir("store");
        let bytes = png_bytes(300, 200);
        let stored = store_media(
            &dir,
            "My Photo.png",
            &bytes,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("存储测试图片失败");

        assert_eq!(stored.mime_type, "image/png");
        assert_eq!(stored.base, "my-photo");
        assert!(stored.file_abs.exists());
        assert_eq!(stored.metadata.width, 300);
        assert_eq!(stored.metadata.height, 200);
        assert_eq!(stored.metadata.filesize, bytes.len() as u64);
        // 300×200 原图未触发阈值与 EXIF 转正：full 仍是上传原件，不记 original_image。
        assert!(stored.metadata.original_image.is_none());
        assert!(stored.metadata.image_meta.is_none());
        assert!(stored.preserved.is_empty());
        let thumb = stored
            .metadata
            .sizes
            .get("thumbnail")
            .expect("应生成 thumbnail 尺寸");
        // G-28：thumbnail 按 WP 缺省裁剪成精确 150×150，不再是等比 150×100。
        assert_eq!((thumb.width, thumb.height), (150, 150));
        assert_eq!(thumb.file, "my-photo-150x150.png");
        let thumb_path = stored.derived.first().expect("应生成派生尺寸文件");
        assert!(thumb_path.exists());
        assert!(
            !stored.metadata.sizes.contains_key("medium"),
            "300 宽原图不放大，不生成 medium"
        );
        assert!(
            !stored.metadata.sizes.contains_key("large"),
            "300 宽原图不放大，不生成 large"
        );
        assert!(
            !stored.metadata.sizes.contains_key("2048x2048"),
            "2048 档不放大，不生成"
        );

        let second = store_media(
            &dir,
            "My Photo.png",
            &bytes,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("重复文件名应自动追加后缀");
        assert_eq!(second.base, "my-photo-2");
        assert!(second.file_abs.exists());

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[tokio::test]
    async fn store_media_generates_full_default_size_set_for_large_original() {
        let dir = test_upload_dir("large");
        let bytes = png_bytes(1600, 1000);
        let stored = store_media(
            &dir,
            "Big Photo.png",
            &bytes,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("大图存储失败");

        let thumbnail = stored
            .metadata
            .sizes
            .get("thumbnail")
            .expect("应生成 thumbnail");
        let medium = stored
            .metadata
            .sizes
            .get("medium")
            .expect("应生成 medium 档");
        let medium_large = stored
            .metadata
            .sizes
            .get("medium_large")
            .expect("应生成 medium_large 档");
        let large = stored.metadata.sizes.get("large").expect("应生成 large 档");
        let size_1536 = stored
            .metadata
            .sizes
            .get("1536x1536")
            .expect("应生成 1536x1536 档");

        // G-28：thumbnail 裁剪到 150×150；其余档按宽等比缩，高不限。
        assert_eq!((thumbnail.width, thumbnail.height), (150, 150));
        assert_eq!(medium.width, 300);
        assert!((186..=188).contains(&medium.height), "{}", medium.height);
        assert_eq!(medium_large.width, 768);
        assert_eq!(medium_large.height, 480);
        assert_eq!(large.width, 1024);
        assert_eq!(large.height, 640);
        assert_eq!(size_1536.width, 1536);
        assert_eq!(size_1536.height, 960);
        assert!(
            !stored.metadata.sizes.contains_key("2048x2048"),
            "1600 宽原图小于 2048，不生成 2048 档"
        );
        assert_eq!(stored.derived.len(), 5, "应生成 5 个派生文件");
        for derived in &stored.derived {
            assert!(derived.exists());
        }

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[tokio::test]
    async fn store_media_scales_down_big_image_and_keeps_original() {
        let dir = test_upload_dir("scaled");
        // 超过 big_image_size_threshold（2560）的原图应另存 `-scaled` 作为 full。
        let bytes = png_bytes(3000, 2000);
        let stored = store_media(
            &dir,
            "Huge Photo.png",
            &bytes,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("超大图存储失败");

        let year_month = chrono::Local::now().format("%Y/%m").to_string();
        assert_eq!(stored.metadata.width, BIG_IMAGE_SIZE_THRESHOLD);
        assert!(
            (1706..=1707).contains(&stored.metadata.height),
            "{}",
            stored.metadata.height
        );
        assert_eq!(
            stored.file_path,
            format!("{year_month}/huge-photo-scaled.png")
        );
        assert_eq!(
            stored.metadata.original_image.as_deref(),
            Some("huge-photo.png"),
            "original_image 记上传原件 basename"
        );
        assert!(stored.metadata.image_meta.is_none(), "未转正时不写方向");

        // 原件与 -scaled 都在磁盘上，原件保持上传字节未被重编码。
        let original_abs = dir.join(&year_month).join("huge-photo.png");
        assert!(original_abs.exists(), "原件必须保留");
        assert_eq!(
            std::fs::read(&original_abs).expect("应能读回原件"),
            bytes,
            "原件字节不得被改动"
        );
        assert!(stored.file_abs.exists());
        let (full, _orientation, _icc) = decode_normalized(
            &std::fs::read(&stored.file_abs).expect("应能读回 -scaled"),
            ImageFormat::Png,
        )
        .expect("应能解码 -scaled");
        assert_eq!(full.width(), BIG_IMAGE_SIZE_THRESHOLD);
        assert_eq!(stored.preserved, vec![original_abs]);

        // 派生档仍从全分辨率原图生成：1536 / 2048 两档都在。
        assert!(stored.metadata.sizes.contains_key("1536x1536"));
        assert!(stored.metadata.sizes.contains_key("2048x2048"));
        assert_eq!(
            stored.metadata.sizes["2048x2048"].width, 2048,
            "2048 档由 3000 宽原图生成"
        );

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[tokio::test]
    async fn store_media_uses_configured_derived_sizes() {
        let dir = test_upload_dir("custom-sizes");
        let bytes = png_bytes(1600, 1000);
        let mut custom = DerivedSizes::defaults();
        custom.thumbnail = (100, 100);
        custom.medium = (200, 0);
        custom.large = (500, 0);
        let stored = store_media(&dir, "Custom Photo.png", &bytes, &default_allowed(), custom)
            .await
            .expect("自定义尺寸存储失败");

        let thumbnail = stored
            .metadata
            .sizes
            .get("thumbnail")
            .expect("应生成 thumbnail");
        let medium = stored
            .metadata
            .sizes
            .get("medium")
            .expect("应生成 medium 档");
        let large = stored.metadata.sizes.get("large").expect("应生成 large 档");

        assert_eq!(
            (thumbnail.width, thumbnail.height),
            (100, 100),
            "缩略图按配置裁剪"
        );
        assert_eq!(medium.width, 200);
        assert_eq!(large.width, 500);
        assert!(medium.height < large.height, "等比缩，高度随宽度变化");

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[tokio::test]
    async fn store_media_rejects_non_image_bytes() {
        let dir = test_upload_dir("reject");
        let err = store_media(
            &dir,
            "fake.png",
            b"not an image",
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect_err("伪造图片应被拒绝");
        assert!(err.contains("无法识别"));
        assert!(
            !dir.join("2026").exists()
                || std::fs::read_dir(dir.join("2026"))
                    .unwrap()
                    .next()
                    .is_none()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn document_mime_maps_controlled_extensions_case_insensitively() {
        assert_eq!(document_mime("pdf"), Some("application/pdf"));
        assert_eq!(document_mime("PDF"), Some("application/pdf"));
        assert_eq!(
            document_mime("docx"),
            Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
        );
        assert_eq!(document_mime("zip"), Some("application/zip"));
        assert_eq!(document_mime("exe"), None);
        assert_eq!(document_mime(""), None);
        assert_eq!(ext_of("report.pdf"), "pdf");
        assert_eq!(ext_of("archive.tar.gz"), "gz");
        assert_eq!(ext_of("noext"), "");
    }

    #[tokio::test]
    async fn store_document_writes_file_without_derivatives() {
        let dir = test_upload_dir("document");
        let bytes = b"%PDF-1.7 minimal placeholder".to_vec();
        let stored = store_media(
            &dir,
            "Quarterly Report.pdf",
            &bytes,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("受控 PDF 文档应能存储");

        assert_eq!(stored.mime_type, "application/pdf");
        assert_eq!(stored.base, "quarterly-report");
        assert_eq!(stored.metadata.width, 0);
        assert_eq!(stored.metadata.height, 0);
        assert_eq!(stored.metadata.filesize, bytes.len() as u64);
        assert!(stored.metadata.sizes.is_empty());
        assert!(stored.derived.is_empty());
        assert!(stored.file_abs.exists());
        assert_eq!(
            std::fs::read(&stored.file_abs).expect("应能读回文档字节"),
            bytes
        );

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[tokio::test]
    async fn store_media_rejects_unsupported_extension() {
        let dir = test_upload_dir("reject-ext");
        let err = store_media(
            &dir,
            "payload.exe",
            b"MZ\x00\x00 payload",
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect_err("不受控扩展名应被拒绝");
        assert!(err.contains("不在允许上传") || err.contains("无法识别") || err.contains("仅支持"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn store_media_respects_configured_allowed_list() {
        let dir = test_upload_dir("configured");
        let bytes = b"plain text body".to_vec();

        // 清单收窄为仅图片：受控文档扩展名应被前置拒绝。
        let image_only: Vec<String> = vec!["png".to_string(), "jpg".to_string()];
        let err = store_media(
            &dir,
            "note.txt",
            &bytes,
            &image_only,
            DerivedSizes::defaults(),
        )
        .await
        .expect_err("清单不含文档时应拒绝");
        assert!(err.contains("不在允许上传"));

        // 清单显式包含 txt 后可落库。
        let txt_allowed: Vec<String> = vec!["txt".to_string()];
        let stored = store_media(
            &dir,
            "note.txt",
            &bytes,
            &txt_allowed,
            DerivedSizes::defaults(),
        )
        .await
        .expect("清单含 txt 时应允许落库");
        assert_eq!(stored.mime_type, "text/plain");
        assert!(stored.file_abs.exists());

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[test]
    fn document_signature_check_accepts_real_signatures() {
        let pdf = b"%PDF-1.7 minimal";
        let zip = [0x50, 0x4B, 0x03, 0x04, 0x14, 0x00].to_vec();
        let docx = [0x50, 0x4B, 0x03, 0x04, 0x14, 0x00].to_vec();
        let ole2 = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1].to_vec();

        assert!(document_signature_check("pdf", pdf).is_ok());
        assert!(document_signature_check("zip", &zip).is_ok());
        assert!(document_signature_check("docx", &docx).is_ok());
        assert!(document_signature_check("xlsx", &zip).is_ok());
        assert!(document_signature_check("pptx", &zip).is_ok());
        assert!(document_signature_check("doc", &ole2).is_ok());
        assert!(document_signature_check("xls", &ole2).is_ok());
        assert!(document_signature_check("ppt", &ole2).is_ok());
        assert!(document_signature_check("txt", b"plain utf-8 text").is_ok());
        assert!(document_signature_check("csv", b"a,b,c\n1,2,3").is_ok());
    }

    #[test]
    fn document_signature_check_rejects_mismatched_signature() {
        let plain = b"not a real office file";
        let pdf = b"%PDF-1.7 x".to_vec();
        let zip = [0x50, 0x4B, 0x03, 0x04, 0x14, 0x00].to_vec();
        let ole2 = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1].to_vec();

        // 扩展名与文件头不符：PDF/压缩包/旧版 Office 均应拒绝。
        assert!(document_signature_check("pdf", plain).is_err());
        assert!(document_signature_check("docx", plain).is_err());
        assert!(document_signature_check("xlsx", plain).is_err());
        assert!(document_signature_check("zip", plain).is_err());
        assert!(document_signature_check("doc", &zip).is_err());
        assert!(document_signature_check("xls", &zip).is_err());
        assert!(document_signature_check("zip", &ole2).is_err());
        assert!(document_signature_check("pdf", &ole2).is_err());

        // 文本类型拒绝含 NUL 的二进制。
        let binary = [0x00, 0x01, 0x02, 0xFF].to_vec();
        assert!(document_signature_check("txt", &binary).is_err());
        assert!(document_signature_check("csv", &pdf).is_ok());
    }

    #[tokio::test]
    async fn store_media_rejects_document_with_wrong_signature() {
        let dir = test_upload_dir("sig-reject");
        // 扩展名是 PDF，内容却是纯文本，魔数不符应在落盘前拒绝。
        let err = store_media(
            &dir,
            "fake.pdf",
            b"plain text disguised as pdf",
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect_err("魔数不符的文档应被拒绝");
        assert!(err.contains("文件头与扩展名不符"));
        assert!(
            !dir.join("2026").exists()
                || std::fs::read_dir(dir.join("2026"))
                    .unwrap()
                    .next()
                    .is_none()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn sample_media_item(mime: &str, file_path: &str) -> MediaItem {
        MediaItem {
            id: 1,
            title: "示例附件".to_string(),
            slug: "sample".to_string(),
            mime_type: mime.to_string(),
            parent_id: 0,
            file_path: file_path.to_string(),
            url: upload_url(file_path),
            alt: String::new(),
            date: "2026-12-29 10:00".to_string(),
            width: None,
            height: None,
            filesize: Some(12),
            thumbnail_file: None,
            thumbnail_url: None,
            thumbnail_width: None,
            thumbnail_height: None,
        }
    }

    #[test]
    fn file_extension_extracts_uppercase_suffix() {
        assert_eq!(file_extension("2026/12/report.pdf"), "PDF");
        assert_eq!(file_extension("note.DOCX"), "DOCX");
        assert_eq!(file_extension("archive.tar.gz"), "GZ");
        assert_eq!(file_extension("no-extension"), "");
        assert_eq!(file_extension(""), "");
    }

    #[test]
    fn type_badge_falls_back_to_mime_subtype_without_extension() {
        assert!(type_badge("2026/12/report.pdf", "application/pdf").contains("PDF"));
        let fallback = type_badge("mystery", "application/octet-stream");
        assert!(fallback.contains("octet-stream"));
    }

    #[test]
    fn media_page_shows_badge_for_document_and_img_for_image() {
        let document = sample_media_item("application/pdf", "2026/12/report.pdf");
        let image = sample_media_item("image/png", "2026/12/cover.png");

        let doc_html = render_media_page(&[document], None, None, 1, 1);
        assert!(doc_html.contains("type-badge"));
        assert!(doc_html.contains("PDF"));
        assert!(!doc_html.contains("<img"), "受控文档不应渲染 img 预览");

        let img_html = render_media_page(&[image], None, None, 1, 1);
        assert!(img_html.contains("<img"), "图片附件应保留 img 预览");
    }

    #[test]
    fn decode_normalized_keeps_dimensions_without_exif_orientation() {
        let bytes = png_bytes(300, 200);
        let (img, orientation, _icc) =
            decode_normalized(&bytes, ImageFormat::Png).expect("PNG 应能解码");
        assert_eq!(orientation, Orientation::NoTransforms);
        assert_eq!((img.width(), img.height()), (300, 200));
    }

    #[test]
    fn decode_normalized_rejects_undecodable_bytes() {
        let err =
            decode_normalized(b"not an image", ImageFormat::Png).expect_err("损坏字节应解码失败");
        assert!(err.contains("图片解码失败") || err.contains("读取图片方向失败"));
    }

    /// 生成一张 300×200、带指定 EXIF orientation（1..=8）标记的 JPEG 字节。
    /// 手工在 SOI 后插入 APP1 段，TIFF IFD0 仅含 orientation 标签。
    fn jpeg_with_exif_orientation(orientation: u16) -> Vec<u8> {
        let base = DynamicImage::ImageRgb8(RgbImage::from_fn(300, 200, |x, y| {
            Rgb([(x * 3 % 256) as u8, (y * 5 % 256) as u8, 128])
        }));
        let mut cursor = Cursor::new(Vec::new());
        base.write_to(&mut cursor, ImageFormat::Jpeg)
            .expect("基准 JPEG 应能编码");
        let jpeg = cursor.into_inner();

        // 最小 TIFF/EXIF IFD0，LittleEndian，仅含 orientation 标签（tag 0x112, SHORT, count 1）。
        let mut exif = Vec::new();
        exif.extend_from_slice(&[0x49, 0x49, 0x2A, 0x00]);
        exif.extend_from_slice(&8u32.to_le_bytes()); // IFD0 起始偏移
        exif.extend_from_slice(&1u16.to_le_bytes()); // 条目数
        exif.extend_from_slice(&0x0112u16.to_le_bytes()); // orientation tag
        exif.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        exif.extend_from_slice(&1u32.to_le_bytes()); // count
        exif.extend_from_slice(&orientation.to_le_bytes());
        exif.extend_from_slice(&0u16.to_le_bytes()); // 值补齐
        exif.extend_from_slice(&0u32.to_le_bytes()); // 下一个 IFD = 0

        let mut body = Vec::new();
        body.extend_from_slice(b"Exif\x00\x00");
        body.extend_from_slice(&exif);

        let segment_len = (body.len() + 2) as u16;
        let mut out = Vec::new();
        out.extend_from_slice(&jpeg[0..2]); // SOI
        out.extend_from_slice(&[0xFF, 0xE1]); // APP1
        out.extend_from_slice(&segment_len.to_be_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn decode_normalized_rotates_exif_orientation_and_swaps_dimensions() {
        let jpeg = jpeg_with_exif_orientation(6); // Rotate90
        let (img, orientation, _icc) =
            decode_normalized(&jpeg, ImageFormat::Jpeg).expect("带 EXIF 的 JPEG 应能解码");
        assert_eq!(orientation, Orientation::Rotate90);
        assert_eq!((img.width(), img.height()), (200, 300));

        // 对照：orientation=1（NoTransforms）时尺寸保持，说明互换由方向标记驱动。
        let upright = jpeg_with_exif_orientation(1);
        let (img1, orientation1, _icc1) =
            decode_normalized(&upright, ImageFormat::Jpeg).expect("直立 JPEG 应能解码");
        assert_eq!(orientation1, Orientation::NoTransforms);
        assert_eq!((img1.width(), img1.height()), (300, 200));
    }

    #[tokio::test]
    async fn store_image_keeps_original_and_writes_rotated_full_for_exif_orientation() {
        let dir = test_upload_dir("reencode");
        let jpeg = jpeg_with_exif_orientation(6); // Rotate90，300×200
        let stored = store_media(
            &dir,
            "portrait.jpg",
            &jpeg,
            &default_allowed(),
            DerivedSizes::defaults(),
        )
        .await
        .expect("带方向 JPEG 应能存储");

        let year_month = chrono::Local::now().format("%Y/%m").to_string();
        // G-29：full 指向另存的 `-rotated`，原件保留且仍带 EXIF 方向标记。
        assert_eq!(
            stored.file_path,
            format!("{year_month}/portrait-rotated.jpg")
        );
        assert_eq!(
            stored.metadata.original_image.as_deref(),
            Some("portrait.jpg")
        );
        assert_eq!(
            stored
                .metadata
                .image_meta
                .as_ref()
                .and_then(|m| m.orientation),
            Some(1),
            "转正后方向标记置 1"
        );
        assert_eq!((stored.metadata.width, stored.metadata.height), (200, 300));
        assert!(stored.metadata.filesize > 0);

        // `-rotated` 是像素已转正的重编码结果：方向标记已清除。
        let written = tokio::fs::read(&stored.file_abs)
            .await
            .expect("应能读回 -rotated 文件");
        let (img, orientation, _icc) =
            decode_normalized(&written, ImageFormat::Jpeg).expect("重编码图应能解码");
        assert_eq!(
            orientation,
            Orientation::NoTransforms,
            "重编码后应清除原方向标记"
        );
        assert_eq!((img.width(), img.height()), (200, 300));

        // 原件保持上传字节（含 orientation=6），供「下载原图」使用。
        let original_abs = dir.join(&year_month).join("portrait.jpg");
        assert!(original_abs.exists(), "原件必须保留");
        assert_eq!(
            std::fs::read(&original_abs).expect("应能读回原件"),
            jpeg,
            "原件字节不得被改动"
        );
        let (_raw, raw_orientation, _icc) =
            decode_normalized(&jpeg, ImageFormat::Jpeg).expect("原件应能解码");
        assert_eq!(raw_orientation, Orientation::Rotate90);

        std::fs::remove_dir_all(&dir).expect("应能清理测试目录");
    }

    #[test]
    fn build_derived_size_crops_thumbnail_and_skips_upscale() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(1600, 1000, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        }));
        let output = DerivedOutput {
            base: "p",
            ext: "png",
            mime_type: "image/png",
        };
        let cropped = build_derived_size(&img, ("thumbnail", 150, 150, true), output, None)
            .expect("裁剪应成功")
            .expect("应生成 thumbnail");
        assert_eq!((cropped.0.width, cropped.0.height), (150, 150));
        assert_eq!(cropped.0.file, "p-150x150.png");

        let wide = build_derived_size(&img, ("medium_large", 768, 0, false), output, None)
            .expect("等比缩应成功")
            .expect("应生成 medium_large");
        assert_eq!((wide.0.width, wide.0.height), (768, 480));

        // 目标大于原图：不放大，返回 None。
        assert!(
            build_derived_size(&img, ("2048x2048", 2048, 2048, false), output, None)
                .expect("应正常返回")
                .is_none()
        );
        // 裁剪目标大于原图：同样不放大。
        assert!(
            build_derived_size(&img, ("thumbnail", 2000, 2000, true), output, None)
                .expect("应正常返回")
                .is_none()
        );

        // WP 口径：目标框是上界，原图高度不足时只裁宽度（200×120 请求 150×150 → 150×120）。
        let small = DynamicImage::ImageRgb8(RgbImage::from_fn(200, 120, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 64])
        }));
        let partial = build_derived_size(&small, ("thumbnail", 150, 150, true), output, None)
            .expect("应正常返回")
            .expect("应生成受高度约束的缩略图");
        assert_eq!((partial.0.width, partial.0.height), (150, 120));
    }

    #[test]
    fn encode_image_preserves_icc_profile_for_png() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(32, 32, |x, y| {
            Rgb([x as u8, y as u8, 200])
        }));
        let sample_icc: &[u8] = b"minimal-fake-icc-profile-bytes";
        let encoded = encode_image(&img, "image/png", Some(sample_icc)).expect("PNG 重编码应成功");
        let (_, _, icc) = decode_normalized(&encoded, ImageFormat::Png).expect("应能解码回读");
        assert_eq!(
            icc.as_deref(),
            Some(sample_icc),
            "PNG 重编码应透传 ICC profile"
        );
    }

    #[test]
    fn encode_image_drops_icc_profile_for_gif() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(32, 32, |x, y| {
            Rgb([x as u8, y as u8, 200])
        }));
        let sample_icc: &[u8] = b"minimal-fake-icc-profile-bytes";
        let encoded = encode_image(&img, "image/gif", Some(sample_icc)).expect("GIF 重编码应成功");
        let (_, _, icc) = decode_normalized(&encoded, ImageFormat::Gif).expect("应能解码回读");
        assert!(icc.is_none(), "GIF 编码器不支持写回 ICC，profile 应被丢弃");
    }

    fn sample_metadata() -> AttachmentMetadata {
        let mut sizes = BTreeMap::new();
        sizes.insert(
            "thumbnail".to_string(),
            AttachmentImageSize {
                file: "2026/12/a-150x100.png".to_string(),
                width: 150,
                height: 100,
                mime_type: "image/png".to_string(),
            },
        );
        sizes.insert(
            "medium".to_string(),
            AttachmentImageSize {
                file: "2026/12/a-300x200.png".to_string(),
                width: 300,
                height: 200,
                mime_type: "image/png".to_string(),
            },
        );
        sizes.insert(
            "large".to_string(),
            AttachmentImageSize {
                file: "2026/12/a-1024x683.png".to_string(),
                width: 1024,
                height: 683,
                mime_type: "image/png".to_string(),
            },
        );
        AttachmentMetadata {
            file: "2026/12/a.png".to_string(),
            width: 1600,
            height: 1067,
            filesize: 2048,
            sizes,
            original_image: None,
            image_meta: None,
        }
    }

    #[test]
    fn srcset_from_metadata_sorts_by_width_and_appends_original() {
        let srcset = srcset_from_metadata(&sample_metadata()).expect("三档派生应生成 srcset");
        assert_eq!(
            srcset,
            "/wp-content/uploads/2026/12/a-150x100.png 150w, \
             /wp-content/uploads/2026/12/a-300x200.png 300w, \
             /wp-content/uploads/2026/12/a-1024x683.png 1024w, \
             /wp-content/uploads/2026/12/a.png 1600w"
        );
    }

    #[test]
    fn srcset_from_metadata_drops_candidates_wider_than_2048() {
        let mut sizes = BTreeMap::new();
        for (file, width) in [
            ("2026/12/b-1024x683.jpg", 1024u32),
            ("2026/12/b-1536x1024.jpg", 1536),
            ("2026/12/b-2048x1365.jpg", 2048),
            ("2026/12/b-2560x1707.jpg", 2560),
        ] {
            sizes.insert(
                format!("{width}"),
                AttachmentImageSize {
                    file: file.to_string(),
                    width,
                    height: width / 3,
                    mime_type: "image/jpeg".to_string(),
                },
            );
        }
        let mut metadata = AttachmentMetadata {
            file: "2026/12/b-scaled.jpg".to_string(),
            width: 2560,
            height: 1707,
            filesize: 1,
            sizes,
            original_image: Some("b.jpg".to_string()),
            image_meta: None,
        };
        let srcset = srcset_from_metadata(&metadata).expect("应有候选");
        assert!(
            srcset.contains("2048w"),
            "2048 档应保留（= 上限）：{srcset}"
        );
        assert!(
            !srcset.contains("2560w"),
            "超过 max_srcset_image_width 的候选必须剔除：{srcset}"
        );

        // 只剩一张超过上限的 full：候选不足两个，不给 srcset。
        metadata.sizes.clear();
        metadata.width = 3000;
        assert!(srcset_from_metadata(&metadata).is_none());
    }

    #[test]
    fn srcset_from_metadata_dedups_same_width() {
        let mut metadata = sample_metadata();
        // 原图宽度与 large 档相同：同宽度只保留一个候选。
        metadata.width = 1024;
        let srcset = srcset_from_metadata(&metadata).expect("仍应有候选");
        assert_eq!(
            srcset.matches("1024w").count(),
            1,
            "同宽度必须去重：{srcset}"
        );
    }

    #[test]
    fn srcset_from_metadata_requires_derivative_and_dimensions() {
        let mut metadata = AttachmentMetadata {
            file: "2026/12/a.png".to_string(),
            width: 1600,
            height: 1067,
            filesize: 1,
            sizes: BTreeMap::new(),
            original_image: None,
            image_meta: None,
        };
        assert!(
            srcset_from_metadata(&metadata).is_none(),
            "没有派生档时不应给 srcset"
        );
        metadata.width = 0;
        assert!(
            srcset_from_metadata(&metadata).is_none(),
            "原图宽度未知时不应给 srcset"
        );
    }

    #[test]
    fn attachment_metadata_from_json_rejects_blank_and_broken() {
        assert!(attachment_metadata_from_json("").is_none());
        assert!(attachment_metadata_from_json("   ").is_none());
        assert!(attachment_metadata_from_json("{").is_none());
        let parsed = attachment_metadata_from_json(
            r#"{"file":"2026/12/a.png","width":160,"height":90,"filesize":10,"sizes":{}}"#,
        )
        .expect("合法元数据应解析");
        assert_eq!(parsed.width, 160);
        // 文档旁路写入的空宽高按「没有元数据」处理，前台不输出尺寸行。
        assert!(
            attachment_metadata_from_json(
                r#"{"file":"2026/12/a.pdf","width":0,"height":0,"filesize":10,"sizes":{}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn parse_rotation_degrees_accepts_only_three_steps() {
        assert_eq!(parse_rotation_degrees("90"), Some(90));
        assert_eq!(parse_rotation_degrees(" 180 "), Some(180));
        assert_eq!(parse_rotation_degrees("270"), Some(270));
        for rejected in ["", "0", "45", "360", "-90", "90.0"] {
            assert_eq!(
                parse_rotation_degrees(rejected),
                None,
                "非法角度应拒绝：{rejected}"
            );
        }
    }

    #[test]
    fn rotate_image_swaps_dimensions_for_quarter_turns() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 2, Rgb([1, 2, 3])));
        let turned = rotate_image(&img, 90).expect("90 度应可旋转");
        assert_eq!((turned.width(), turned.height()), (2, 4));
        let half = rotate_image(&img, 180).expect("180 度应可旋转");
        assert_eq!((half.width(), half.height()), (4, 2));
        let three_quarter = rotate_image(&img, 270).expect("270 度应可旋转");
        assert_eq!((three_quarter.width(), three_quarter.height()), (2, 4));
        assert!(rotate_image(&img, 45).is_none(), "45 度不在支持范围内");
    }

    fn sample_attachment() -> AttachmentRecord {
        AttachmentRecord {
            id: 7,
            title: "示例封面".to_string(),
            slug: "cover".to_string(),
            mime_type: "image/png".to_string(),
            parent_id: 3,
            file_path: "2026/12/a.png".to_string(),
            alt: "封面替代文本".to_string(),
            date: "2026-12-31 10:00:00".to_string(),
            metadata: String::new(),
        }
    }

    #[test]
    fn render_attachment_page_outputs_srcset_and_parent_link() {
        let record = sample_attachment();
        let options = SiteOptions::default();
        let metadata = sample_metadata();
        let html = render_attachment_page(
            &record,
            Some(&metadata),
            &options,
            Some(("示例文章", "http://localhost:8080/sample/".to_string())),
        );
        assert!(
            html.contains(r#"alt="封面替代文本" srcset=""#),
            "应输出 srcset 属性：{html}"
        );
        assert!(
            html.contains("/wp-content/uploads/2026/12/a-150x100.png 150w"),
            "srcset 应含派生档：{html}"
        );
        assert!(
            html.contains(r#"<a href="http://localhost:8080/sample/">示例文章</a>"#),
            "应输出归属文章链接：{html}"
        );
        assert!(html.contains("尺寸：1600 × 1067 像素"), "应输出尺寸行");
        assert!(
            html.contains("文件大小：2.0 KB"),
            "应格式化文件大小：{html}"
        );

        // 无派生档：只给单张 src，不输出 srcset。
        let bare = AttachmentMetadata {
            file: "2026/12/a.png".to_string(),
            width: 100,
            height: 80,
            filesize: 10,
            sizes: BTreeMap::new(),
            original_image: None,
            image_meta: None,
        };
        let plain = render_attachment_page(&record, Some(&bare), &options, None);
        assert!(
            !plain.contains("srcset="),
            "无派生档时不应有 srcset：{plain}"
        );
        assert!(plain.contains(r#"<img src="/wp-content/uploads/2026/12/a.png""#));

        // 非图片：给文件直链，不输出 img。
        let document = AttachmentRecord {
            mime_type: "application/pdf".to_string(),
            file_path: "2026/12/a.pdf".to_string(),
            ..sample_attachment()
        };
        let doc_html = render_attachment_page(&document, None, &options, None);
        assert!(
            doc_html
                .contains(r#"<a href="/wp-content/uploads/2026/12/a.pdf">下载 / 查看附件文件</a>"#),
            "非图片应给文件直链：{doc_html}"
        );
        assert!(!doc_html.contains("<img"), "非图片不应输出 img");
    }
}
