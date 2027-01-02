//! 跨模块通用小工具。

/// 转义 HTML 文本，防止在模板插值处注入标签。
pub fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// 百分号编码查询参数值（保留未保留字符之外的安全字符）。
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Gravatar 头像默认尺寸（像素，对齐 WP 讨论设置头像尺寸缺省口径）。
pub const GRAVATAR_DEFAULT_SIZE: u16 = 96;

/// 默认头像样式白名单（对齐 WP 讨论设置默认头像选择；Gravatar `d` 参数透传值）。
const AVATAR_DEFAULT_ALLOWED: [&str; 6] = [
    "mp",
    "identicon",
    "monsterid",
    "wavatar",
    "retro",
    "robohash",
];

/// 归一化 `avatar_default` 选项：WP 旧称 `mystery` 映射到 `mp`；白名单外非法 / 空值回退 `mp`。
pub fn normalize_avatar_default(raw: &str) -> String {
    let value = raw.trim().to_lowercase();
    match value.as_str() {
        "mystery" => "mp".to_string(),
        v if AVATAR_DEFAULT_ALLOWED.contains(&v) => v.to_string(),
        _ => "mp".to_string(),
    }
}

/// 派生 Gravatar 头像 URL：邮箱 trim + 小写后取 MD5 小写十六进制；空邮箱回退所选默认头像样式。
/// `default_style` 经 [`normalize_avatar_default`] 归一化。固定尺寸；是否展示头像由 `show_avatars` 开关控制。
pub fn gravatar_url(email: &str, size: u16, default_style: &str) -> String {
    let trimmed = email.trim().to_lowercase();
    let size = size.max(1);
    let default = normalize_avatar_default(default_style);
    if trimmed.is_empty() {
        return format!("https://www.gravatar.com/avatar/?s={size}&d={default}&r=g");
    }
    let digest = md5::compute(trimmed.as_bytes());
    format!("https://www.gravatar.com/avatar/{digest:x}?s={size}&d={default}&r=g")
}

/// WP `post_name` slug 最大长度（编码后字符串长度，对齐 `_truncate_post_slug` 默认值）。
pub const SLUG_MAX_LEN: usize = 200;

/// 西里尔 / 希腊字母到 ASCII 拉丁化的补充映射，对齐 WP `remove_accents()` 旧字符表的常见转写口径；
/// 表内未覆盖的扩展字母（如部分乌克兰 / 白俄罗斯字母、希腊扩展符号）仍走非 ASCII 百分号编码。
const NON_LATIN_TRANSLIT: &[(char, &str)] = &[
    // 西里尔（俄语核心字母 + Ё）
    ('А', "a"),
    ('Б', "b"),
    ('В', "v"),
    ('Г', "g"),
    ('Д', "d"),
    ('Е', "e"),
    ('Ё', "e"),
    ('Ж', "zh"),
    ('З', "z"),
    ('И', "i"),
    ('Й', "j"),
    ('К', "k"),
    ('Л', "l"),
    ('М', "m"),
    ('Н', "n"),
    ('О', "o"),
    ('П', "p"),
    ('Р', "r"),
    ('С', "s"),
    ('Т', "t"),
    ('У', "u"),
    ('Ф', "f"),
    ('Х', "kh"),
    ('Ц', "ts"),
    ('Ч', "ch"),
    ('Ш', "sh"),
    ('Щ', "shch"),
    ('Ъ', ""),
    ('Ы', "y"),
    ('Ь', ""),
    ('Э', "e"),
    ('Ю', "yu"),
    ('Я', "ya"),
    ('а', "a"),
    ('б', "b"),
    ('в', "v"),
    ('г', "g"),
    ('д', "d"),
    ('е', "e"),
    ('ё', "e"),
    ('ж', "zh"),
    ('з', "z"),
    ('и', "i"),
    ('й', "j"),
    ('к', "k"),
    ('л', "l"),
    ('м', "m"),
    ('н', "n"),
    ('о', "o"),
    ('п', "p"),
    ('р', "r"),
    ('с', "s"),
    ('т', "t"),
    ('у', "u"),
    ('ф', "f"),
    ('х', "kh"),
    ('ц', "ts"),
    ('ч', "ch"),
    ('ш', "sh"),
    ('щ', "shch"),
    ('ъ', ""),
    ('ы', "y"),
    ('ь', ""),
    ('э', "e"),
    ('ю', "yu"),
    ('я', "ya"),
    // 希腊（基础字母 + 词尾 ς + 带 tonos 元音）
    ('Α', "a"),
    ('Β', "b"),
    ('Γ', "g"),
    ('Δ', "d"),
    ('Ε', "e"),
    ('Ζ', "z"),
    ('Η', "e"),
    ('Θ', "th"),
    ('Ι', "i"),
    ('Κ', "k"),
    ('Λ', "l"),
    ('Μ', "m"),
    ('Ν', "n"),
    ('Ξ', "x"),
    ('Ο', "o"),
    ('Π', "p"),
    ('Ρ', "r"),
    ('Σ', "s"),
    ('Τ', "t"),
    ('Υ', "u"),
    ('Φ', "f"),
    ('Χ', "ch"),
    ('Ψ', "ps"),
    ('Ω', "o"),
    ('α', "a"),
    ('β', "b"),
    ('γ', "g"),
    ('δ', "d"),
    ('ε', "e"),
    ('ζ', "z"),
    ('η', "e"),
    ('θ', "th"),
    ('ι', "i"),
    ('κ', "k"),
    ('λ', "l"),
    ('μ', "m"),
    ('ν', "n"),
    ('ξ', "x"),
    ('ο', "o"),
    ('π', "p"),
    ('ρ', "r"),
    ('σ', "s"),
    ('τ', "t"),
    ('υ', "u"),
    ('φ', "f"),
    ('χ', "ch"),
    ('ψ', "ps"),
    ('ω', "o"),
    ('ς', "s"),
    ('ά', "a"),
    ('έ', "e"),
    ('ή', "e"),
    ('ί', "i"),
    ('ό', "o"),
    ('ύ', "u"),
    ('ώ', "o"),
];

/// 拉丁-1 及常见重音字符去重音，转写为 ASCII 等价字母串；无法转写返回 `None`。
/// 对齐 WP `remove_accents()`：拉丁重音直接映射，西里尔 / 希腊查 `NON_LATIN_TRANSLIT` 补充表。
fn remove_accent(ch: char) -> Option<&'static str> {
    match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => {
            Some("a")
        }
        'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' => Some("e"),
        'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' => Some("i"),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' => Some("o"),
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' => Some("u"),
        'Ý' | 'ý' => Some("y"),
        'Ç' | 'ç' => Some("c"),
        'Ñ' | 'ñ' => Some("n"),
        'Ø' | 'ø' => Some("o"),
        'Æ' | 'æ' => Some("ae"),
        'Œ' | 'œ' => Some("oe"),
        'ß' => Some("ss"),
        _ => NON_LATIN_TRANSLIT
            .iter()
            .find(|(c, _)| *c == ch)
            .map(|(_, s)| *s),
    }
}

/// 把单个非 ASCII 字符按 UTF-8 字节做小写百分号编码，对齐 WP `utf8_uri_encode()`。
fn encode_non_ascii(out: &mut String, ch: char) {
    let mut buf = [0u8; 4];
    let encoded = ch.encode_utf8(&mut buf);
    for byte in encoded.as_bytes() {
        out.push_str(&format!("%{byte:02x}"));
    }
}

/// 截断到 SLUG_MAX_LEN（编码后字符串长度），末尾回退到完整百分号三元组边界并去掉连字符。
/// 对齐 WP `_truncate_post_slug()`：超长时对解码内容重新编码，末尾去 `-`。
fn truncate_slug(slug: &str) -> String {
    if slug.len() <= SLUG_MAX_LEN {
        return slug.to_string();
    }
    let mut cut = SLUG_MAX_LEN;
    // 若切点落在某个 `%xx` 三元组内部（`%` 后仅剩 1 或 2 个十六进制字符），
    // 回退到该三元组起点之前，避免留下半截编码片段。
    if let Some(last_pct) = slug[..cut].rfind('%') {
        let tail_len = cut - last_pct - 1;
        if (1..=2).contains(&tail_len) {
            cut = last_pct;
        }
    }
    let truncated = slug[..cut].trim_matches('-');
    truncated.to_string()
}

/// 对齐 WP `sanitize_title()` / `sanitize_title_with_dashes()` 生成 URL slug：
/// ASCII 字母数字小写保留；分隔符与标点转连字符并合并去首尾；重音字符转 ASCII；
/// 其余非 ASCII 字符按 UTF-8 字节小写百分号编码；超长截断。返回空串表示清洗后无有效内容。
pub fn sanitize_slug(input: &str) -> String {
    let mut cleaned = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_lowercase());
        } else if ch == '%' {
            // 保留已有的合法百分号三元组（入库形态），避免把 `%XX` 再次打散；非法 `%` 转连字符。
            let h1 = chars.next();
            let h2 = chars.next();
            match (h1, h2) {
                (Some(a), Some(b)) if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
                    cleaned.push('%');
                    cleaned.push(a.to_ascii_lowercase());
                    cleaned.push(b.to_ascii_lowercase());
                }
                _ => cleaned.push('-'),
            }
        } else if ch.is_ascii() {
            // 空格、下划线、斜杠及各类标点统一转连字符。
            cleaned.push('-');
        } else if let Some(base) = remove_accent(ch) {
            cleaned.push_str(base);
        } else {
            encode_non_ascii(&mut cleaned, ch);
        }
    }

    let mut merged = String::with_capacity(cleaned.len());
    let mut prev_dash = false;
    for ch in cleaned.chars() {
        if ch == '-' {
            if !prev_dash {
                merged.push('-');
            }
            prev_dash = true;
        } else {
            merged.push(ch);
            prev_dash = false;
        }
    }
    let trimmed = merged.trim_matches('-');
    truncate_slug(trimmed)
}

/// 路由侧 slug 规范化：Axum 已把路径百分号序列解码为原始 UTF-8，
/// 查询入库前用同一函数重新编码为 DB 存储形态，保证编码 slug 可被 URL 命中。
pub fn normalize_path_slug(input: &str) -> String {
    sanitize_slug(input)
}

/// 从 `YYYY-MM-DD HH:MM:SS` 取年 / 月 / 日；月、日去前导零（对齐 WP `monthnum` / `day`）。
fn split_post_date(date: &str) -> (String, String, String) {
    let parts: Vec<&str> = date.split('-').collect();
    let year = parts.first().unwrap_or(&"").trim().to_string();
    let month = parts
        .get(1)
        .unwrap_or(&"")
        .trim_start_matches('0')
        .to_string();
    let day = parts
        .get(2)
        .map(|d| d.split(' ').next().unwrap_or("").trim_start_matches('0'))
        .unwrap_or_default()
        .to_string();
    (year, month, day)
}

/// 按 `permalink_structure` 展开文章固定链接。
///
/// 支持标签：`%postname%` / `%pagename%`（slug，空 slug 回退文章 ID）、`%post_id%`、
/// `%year%`、`%monthnum%`、`%day%`、`%category%`（主分类 slug）、`%author%`（作者
/// `user_nicename`）、`%tag%`（第一个标签 slug）。结构为空或不含标签时按 Plain 模式生成
/// `?p=ID`。对齐 WP `get_permalink()` / `get_post_format_link()` 的标签展开口径。
///
/// `category` 为空时回退 WP 默认分类 slug `uncategorized`；`author_nicename` 为空时回退
/// `author`；`tag` 为空时回退 `tag`——三者只在归属数据缺失时出现，避免展开出空段把路径打断。
#[allow(clippy::too_many_arguments)]
pub fn build_post_permalink(
    structure: &str,
    home: &str,
    post_id: i64,
    slug: &str,
    date: &str,
    category: &str,
    author_nicename: &str,
    tag: &str,
) -> String {
    let home = home.trim_end_matches('/');
    let structure = structure.trim();
    if structure.is_empty() || !structure.contains('%') {
        return format!("{home}?p={post_id}");
    }
    let (year, month, day) = split_post_date(date);
    let postname = if slug.is_empty() {
        post_id.to_string()
    } else {
        slug.to_string()
    };
    let category = match category.trim() {
        "" => "uncategorized",
        value => value,
    };
    let author_nicename = match author_nicename.trim() {
        "" => "author",
        value => value,
    };
    let tag = match tag.trim() {
        "" => "tag",
        value => value,
    };
    let path = structure
        .replace("%postname%", &postname)
        .replace("%pagename%", &postname)
        .replace("%post_id%", &post_id.to_string())
        .replace("%year%", &year)
        .replace("%monthnum%", &month)
        .replace("%day%", &day)
        .replace("%category%", category)
        .replace("%author%", author_nicename)
        .replace("%tag%", tag);
    let path = path.trim_matches('/');
    if path.is_empty() {
        format!("{home}?p={post_id}")
    } else {
        // WP `get_permalink()` 在 pretty permalink 下以 `/` 结尾（`/%postname%/`），
        // 这里统一补尾斜杠；带查询串的 `?p=` 形态不动。
        format!("{home}/{path}/")
    }
}

/// 日期归档目标：年 / 年+月 / 年+月+日，对应 WP 的 `is_year()` / `is_month()` / `is_day()`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateArchive {
    pub year: u32,
    pub month: Option<u32>,
    pub day: Option<u32>,
}

impl DateArchive {
    /// 归档页标题，形如「2027 年」「2027 年 1 月」「2027 年 1 月 2 日」（对齐 WP 的日期归档标题）。
    pub fn title(&self) -> String {
        match (self.month, self.day) {
            (Some(month), Some(day)) => format!("{} 年 {} 月 {} 日", self.year, month, day),
            (Some(month), None) => format!("{} 年 {} 月", self.year, month),
            _ => format!("{} 年", self.year),
        }
    }

    /// 归档页自身的路径（不含 `home`），用于分页链接拼接。
    pub fn base_path(&self) -> String {
        match (self.month, self.day) {
            (Some(month), Some(day)) => format!("/{}/{}/{}", self.year, month, day),
            (Some(month), None) => format!("/{}/{}", self.year, month),
            _ => format!("/{}", self.year),
        }
    }

    /// 零填充的规范路径（`/2027/01/02`）：301 规范化与 `sitemap.xml` 使用同一形态，
    /// 避免 `/2027/1` 与 `/2027/01` 被搜索引擎当成两个页面。
    pub fn canonical_path(&self) -> String {
        match (self.month, self.day) {
            (Some(month), Some(day)) => format!("/{}/{:02}/{:02}", self.year, month, day),
            (Some(month), None) => format!("/{}/{:02}", self.year, month),
            _ => format!("/{}", self.year),
        }
    }

    /// 左闭右闭的本地时间区间（`post_date` 存的就是站点本地时间，直接按字符串比较）。
    pub fn bounds(&self) -> (String, String) {
        let month = self.month.unwrap_or(1);
        let day = self.day.unwrap_or(1);
        let last_month = self.month.unwrap_or(12);
        let last_day = match self.day {
            Some(day) => day,
            None => days_in_month(self.year, last_month),
        };
        (
            format!("{:04}-{:02}-{:02} 00:00:00", self.year, month, day),
            format!(
                "{:04}-{:02}-{:02} 23:59:59",
                self.year, last_month, last_day
            ),
        )
    }
}

/// 闰年判定（格里高利历规则），只用于按月的末日照界。
fn is_leap_year(year: u32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// 当月天数；用于月归档的上界，避免出现 `2027-02-31` 这类非法日期字面量。
fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 31,
    }
}

/// 把 1–3 段纯数字路径解析成日期归档目标；不匹配返回 `None`。
///
/// 形态校验口径：年份必须 4 位数字，月 / 日 1–2 位数字，月 1–12，日 1–当月天数。
/// 只做形态与日历合法性校验，不校验该日期下是否真有文章（由调用方查库后决定 404）。
///
/// 与 WP 的关系：WP 的 rewrite 规则里 `permalink` 结构先于 `date` 规则注册，因此本函数只在
/// 调用方确认「结构形态不匹配」后使用——结构匹配但文章不存在时仍应 404，不回溯到日期归档。
pub fn date_archive_from_segments(segments: &[&str]) -> Option<DateArchive> {
    if segments.is_empty() || segments.len() > 3 {
        return None;
    }
    let digits = |value: &str, max_len: usize| -> Option<u32> {
        if value.is_empty() || value.len() > max_len || !value.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        value.parse::<u32>().ok()
    };
    let year = digits(segments[0], 4)?;
    if segments[0].len() != 4 {
        return None;
    }
    let month = match segments.get(1) {
        Some(value) => {
            let month = digits(value, 2)?;
            if !(1..=12).contains(&month) {
                return None;
            }
            Some(month)
        }
        None => None,
    };
    let day = match segments.get(2) {
        Some(value) => {
            let day = digits(value, 2)?;
            let limit = days_in_month(year, month.unwrap_or(1));
            if day < 1 || day > limit {
                return None;
            }
            Some(day)
        }
        None => None,
    };
    Some(DateArchive { year, month, day })
}

/// 按 `permalink_structure` 把请求路径段解析回文章 slug，用于服务日期型 / 分类型 /
/// 作者型自定义结构。
///
/// 支持结构与生成侧一致的标签：`%year%`（4 位数字）、`%monthnum%` / `%day%`（1–2 位数字）、
/// `%category%` / `%author%`（非空单段，只做形态校验，不校验术语 / 作者是否存在）、
/// `%postname%` / `%pagename%`（必须是最后一段）。出现未支持标签（如 `%post_id%`）、
/// 单段里混排标签与字面量、日期段不是数字、段数与结构不一致时返回 `None`，由调用方继续
/// 走归档匹配或 404。
///
/// 与 WP 的差异：WP 会校验日期段是否与文章日期一致、分类 / 作者段是否与文章归属一致，
/// 并对错误链接做 301 规范化；这里只按 slug 定位文章，形态段仅作形态校验（避免历史链接失效）。
pub fn permalink_slug_from_segments(structure: &str, segments: &[&str]) -> Option<String> {
    let structure = structure.trim();
    if structure.is_empty() || !structure.contains('%') {
        return None;
    }
    let parts: Vec<&str> = structure
        .split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() != segments.len() {
        return None;
    }
    let mut slug: Option<String> = None;
    for (index, part) in parts.iter().enumerate() {
        let segment = segments[index];
        let is_last = index + 1 == parts.len();
        match *part {
            "%year%" => {
                if segment.len() != 4 || !segment.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
            }
            "%monthnum%" | "%day%" => {
                if segment.is_empty()
                    || segment.len() > 2
                    || !segment.chars().all(|c| c.is_ascii_digit())
                {
                    return None;
                }
            }
            "%category%" | "%author%" | "%tag%" => {
                if segment.is_empty() {
                    return None;
                }
            }
            "%postname%" | "%pagename%" => {
                if !is_last || segment.is_empty() {
                    return None;
                }
                slug = Some(segment.to_string());
            }
            tag if tag.contains('%') => return None,
            literal => {
                if segment != literal {
                    return None;
                }
            }
        }
    }
    slug
}

/// 按 `permalink_structure` 把请求路径段解析回文章 ID，用于服务含 `%post_id%` 的自定义结构
/// （形如 `/archives/%post_id%/`）。
///
/// 结构与 `permalink_slug_from_segments` 共用同一套形态校验，区别只有落点：这里取
/// `%post_id%` 段的十进制 ID。以下情况返回 `None`：结构不含 `%post_id%`、`%post_id%` 不在
/// 最后一段、结构同时含 `%postname%` / `%pagename%`（WP 允许混排，这里明确不支持）、
/// 段数不一致、日期段不是数字、字面量段不匹配。
pub fn permalink_post_id_from_segments(structure: &str, segments: &[&str]) -> Option<i64> {
    let structure = structure.trim();
    if structure.is_empty() || !structure.contains("%post_id%") {
        return None;
    }
    if structure.contains("%postname%") || structure.contains("%pagename%") {
        return None;
    }
    let parts: Vec<&str> = structure
        .split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() != segments.len() {
        return None;
    }
    let mut post_id: Option<i64> = None;
    for (index, part) in parts.iter().enumerate() {
        let segment = segments[index];
        let is_last = index + 1 == parts.len();
        match *part {
            "%year%" => {
                if segment.len() != 4 || !segment.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
            }
            "%monthnum%" | "%day%" => {
                if segment.is_empty()
                    || segment.len() > 2
                    || !segment.chars().all(|c| c.is_ascii_digit())
                {
                    return None;
                }
            }
            "%category%" | "%author%" | "%tag%" => {
                if segment.is_empty() {
                    return None;
                }
            }
            "%post_id%" => {
                if !is_last || segment.is_empty() || !segment.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                post_id = segment.parse::<i64>().ok().filter(|id| *id > 0);
                // 纯数字但为 0 或超出 i64 的段不视为文章 ID。
                post_id?;
            }
            tag if tag.contains('%') => return None,
            literal => {
                if segment != literal {
                    return None;
                }
            }
        }
    }
    post_id
}

/// 后台列表页码越界时的规范地址：WP `WP_List_Table::set_pagination_args()` 会
/// `wp_redirect( add_query_arg( 'paged', $total_pages ) )`，即 302 回最后一页。
/// 未越界、或本来就没有数据（`total_pages <= 0`）时返回 `None`。
/// `suffix` 是已编码的筛选串（带前导 `&`），保证跳转后筛选条件不丢。
pub fn admin_paged_overflow_location(
    base: &str,
    page: i64,
    total_pages: i64,
    suffix: &str,
) -> Option<String> {
    if total_pages <= 0 || page <= total_pages {
        return None;
    }
    Some(format!("{base}?paged={total_pages}{suffix}"))
}

/// WP `is_protected_meta()`：以 `_` 开头的 meta key 视为内部键。后台自定义字段
/// 既不展示也不允许编辑（决策 Q22），内部键只由代码维护（`_thumbnail_id`、
/// `_wp_attachment_metadata` 等）。
pub fn is_protected_meta_key(key: &str) -> bool {
    key.starts_with('_')
}

/// 校验后台提交的自定义字段键名。口径取 WP 自定义字段框的约束：不能为空、不能带空白、
/// 不能以下划线开头（内部键）、长度不超过 191 字符（`wp_postmeta.meta_key` 索引安全上限）。
/// 通过时返回裁剪后的键名。
pub fn validate_custom_meta_key(raw: &str) -> Result<String, &'static str> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("字段名不能为空");
    }
    if is_protected_meta_key(key) {
        return Err("以下划线开头的字段为内部字段，不可编辑");
    }
    if key.chars().any(|c| c.is_whitespace()) {
        return Err("字段名不能包含空白字符");
    }
    if key.chars().count() > 191 {
        return Err("字段名过长（上限 191 字符）");
    }
    Ok(key.to_string())
}

/// 后台列表分页导航；仅一页时返回空串。`base_path` 为分页链接前缀（不含查询串），
/// `query_key` 为筛选关键词参数名。
///
/// 后台沿用查询串形态，参数名 `paged`——与 WP 后台 `WP_List_Table::get_pagenum()` 读取
/// `$_REQUEST['paged']`、翻页链接 `add_query_arg( 'paged', … )` 的口径一致；
/// 前台归档另走 [`render_archive_pagination`] 的路径形态。
pub fn render_pagination(
    page: i64,
    total_pages: i64,
    search: &str,
    base_path: &str,
    query_key: &str,
) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let search_part = if search.trim().is_empty() {
        String::new()
    } else {
        format!("&{query_key}={}", url_encode(search))
    };
    let mut links: Vec<String> = Vec::new();
    if page > 1 {
        links.push(format!(
            r#"<a href="{base}?paged={prev}{search}">上一页</a>"#,
            base = html_escape(base_path),
            prev = page - 1,
            search = search_part
        ));
    }
    if page < total_pages {
        links.push(format!(
            r#"<a href="{base}?paged={next}{search}">下一页</a>"#,
            base = html_escape(base_path),
            next = page + 1,
            search = search_part
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

/// 前台归档第 N 页的路径，对齐 WP `get_pagenum_link()` 生成的 `/page/N/` 形态：
/// 归档基路径 + `page/N/`；第 1 页回落到基路径本身（WP 的首屏不带 `page/1`）。
///
/// 基路径先归一成带尾斜杠的目录形态：首页 `/`、`/category/tech/`、`/2027/01/`。
pub fn page_path(base_path: &str, page: i64) -> String {
    let base = normalize_directory_base(base_path);
    if page <= 1 {
        base
    } else {
        format!("{base}page/{page}/")
    }
}

fn normalize_directory_base(base_path: &str) -> String {
    let trimmed = base_path.trim().trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}/")
    }
}

/// 前台归档分页导航（路径形态 + `rel="prev/next"`，`docs/17` G-24）：仅一页时返回空串。
///
/// 与后台的 [`render_pagination`] 区分开：前台分页走 `/page/N/`，后台仍是 `?page=N`。
/// 搜索页在路径后带 `?s=关键词`，与 WP 在 `get_pagenum_link()` 里保留查询参数一致。
pub fn render_archive_pagination(
    page: i64,
    total_pages: i64,
    search: &str,
    base_path: &str,
    query_key: &str,
) -> String {
    if total_pages <= 1 {
        return String::new();
    }
    let search_part = if search.trim().is_empty() {
        String::new()
    } else {
        format!("?{query_key}={}", url_encode(search))
    };
    let mut links: Vec<String> = Vec::new();
    if page > 1 {
        let href = format!("{}{}", page_path(base_path, page - 1), search_part);
        links.push(format!(
            r#"<a class="prev page-numbers" rel="prev" href="{}">上一页</a>"#,
            html_escape(&href)
        ));
    }
    if page < total_pages {
        let href = format!("{}{}", page_path(base_path, page + 1), search_part);
        links.push(format!(
            r#"<a class="next page-numbers" rel="next" href="{}">下一页</a>"#,
            html_escape(&href)
        ));
    }
    if links.is_empty() {
        String::new()
    } else {
        format!("<nav class=\"pagination\">{}</nav>", links.join(" "))
    }
}

/// 静态首页候选：必须是已发布的页面（`post_type=page` 且 `status=publish`）。
pub fn is_published_page(post_type: &str, status: &str) -> bool {
    post_type == "page" && status == "publish"
}

/// 列表摘要默认最大字符数（手写摘要不截断；仅正文回退时使用）。
pub const EXCERPT_MAX_CHARS: usize = 120;

/// 剥除 HTML 标签并折叠连续空白。
fn strip_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 取列表摘要：手写摘要非空时原样返回；为空则从正文剥标签后按字符截断，超长补省略号。
pub fn excerpt_text(excerpt: &str, content: &str, max_chars: usize) -> String {
    let trimmed = excerpt.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    let plain = strip_html(content);
    let plain = plain.trim();
    if plain.chars().count() <= max_chars {
        return plain.to_string();
    }
    let mut out: String = plain.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 单行差异标记：对齐 LCS 后的行归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTag {
    /// 两版共有行。
    Same,
    /// 仅旧版存在（当前版本相对被删除）。
    Removed,
    /// 仅新版存在（被修订快照新增 / 改动后落入新版）。
    Added,
}

/// 单行差异结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub tag: DiffTag,
    pub text: String,
}

/// 内联片段标记：字符级 LCS 对齐后的片段归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineTag {
    /// 两版共有字符。
    Same,
    /// 仅旧版存在（被删除）。
    Removed,
    /// 仅新版存在（新增）。
    Added,
}

/// 内联对比片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineSegment {
    pub tag: InlineTag,
    pub text: String,
}

/// 单行内字符级 LCS 对比：返回对齐后的字符片段序列；相邻同标记片段已合并。
/// 用于修订对比的词内 `<ins>/<del>` 高亮；按字符对齐，中文逐字、英文按字符。
pub fn diff_inline(old: &str, new: &str) -> Vec<InlineSegment> {
    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    let n = old.len();
    let m = new.len();

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut raw: Vec<InlineSegment> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            push_inline(&mut raw, InlineTag::Same, old[i]);
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            push_inline(&mut raw, InlineTag::Removed, old[i]);
            i += 1;
        } else {
            push_inline(&mut raw, InlineTag::Added, new[j]);
            j += 1;
        }
    }
    while i < n {
        push_inline(&mut raw, InlineTag::Removed, old[i]);
        i += 1;
    }
    while j < m {
        push_inline(&mut raw, InlineTag::Added, new[j]);
        j += 1;
    }
    raw
}

/// 带内联片段的差异行：`segments` 为该行字符级 LCS 结果，供左右两栏按侧过滤。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RichLine {
    pub tag: DiffTag,
    pub segments: Vec<InlineSegment>,
}

/// 单行字符数超过该阈值时不做内联 LCS，回退整行高亮，避免长段落字符级 O(n·m) 卡顿。
const INLINE_CHAR_LIMIT: usize = 200;

fn same_segments(text: &str) -> Vec<InlineSegment> {
    vec![InlineSegment {
        tag: InlineTag::Same,
        text: text.to_string(),
    }]
}

/// 行级对比并对被替换的相邻行做字符级内联对齐。
///
/// 行级 LCS 产出的 Removed / Added 行按出现顺序逐对 zip 配对；配对成功的两行共享同一组
/// 内联片段，未配对的行回退整行 Same 片段。超长行（超 `INLINE_CHAR_LIMIT`）不做内联。
pub fn diff_lines_inline(old: &str, new: &str) -> Vec<RichLine> {
    let lines = diff_lines(old, new);
    let removed: Vec<&DiffLine> = lines.iter().filter(|l| l.tag == DiffTag::Removed).collect();
    let added: Vec<&DiffLine> = lines.iter().filter(|l| l.tag == DiffTag::Added).collect();

    let mut ri = 0usize;
    let mut ai = 0usize;
    let mut out: Vec<RichLine> = Vec::new();
    for line in &lines {
        match line.tag {
            DiffTag::Same => out.push(RichLine {
                tag: DiffTag::Same,
                segments: same_segments(&line.text),
            }),
            DiffTag::Removed => {
                let segments = match added.get(ri) {
                    Some(add)
                        if line.text.chars().count() <= INLINE_CHAR_LIMIT
                            && add.text.chars().count() <= INLINE_CHAR_LIMIT =>
                    {
                        diff_inline(&line.text, &add.text)
                    }
                    _ => same_segments(&line.text),
                };
                out.push(RichLine {
                    tag: DiffTag::Removed,
                    segments,
                });
                ri += 1;
            }
            DiffTag::Added => {
                let segments = match removed.get(ai) {
                    Some(rem)
                        if line.text.chars().count() <= INLINE_CHAR_LIMIT
                            && rem.text.chars().count() <= INLINE_CHAR_LIMIT =>
                    {
                        diff_inline(&rem.text, &line.text)
                    }
                    _ => same_segments(&line.text),
                };
                out.push(RichLine {
                    tag: DiffTag::Added,
                    segments,
                });
                ai += 1;
            }
        }
    }
    out
}

fn push_inline(segments: &mut Vec<InlineSegment>, tag: InlineTag, ch: char) {
    if let Some(last) = segments.last_mut()
        && last.tag == tag
    {
        last.text.push(ch);
    } else {
        segments.push(InlineSegment {
            tag,
            text: ch.to_string(),
        });
    }
}

/// 行级 LCS 文本对比：返回对齐后的行序列；`Same` 为共有行，`Removed` 仅旧版有，
/// `Added` 仅新版有。按行拆分（去掉行尾 `\r`），不做词内高亮。
pub fn diff_lines(old: &str, new: &str) -> Vec<DiffLine> {
    let old: Vec<&str> = old.lines().map(|s| s.trim_end_matches('\r')).collect();
    let new: Vec<&str> = new.lines().map(|s| s.trim_end_matches('\r')).collect();
    let n = old.len();
    let m = new.len();

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out: Vec<DiffLine> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            out.push(DiffLine {
                tag: DiffTag::Same,
                text: old[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(DiffLine {
                tag: DiffTag::Removed,
                text: old[i].to_string(),
            });
            i += 1;
        } else {
            out.push(DiffLine {
                tag: DiffTag::Added,
                text: new[j].to_string(),
            });
            j += 1;
        }
    }
    while i < n {
        out.push(DiffLine {
            tag: DiffTag::Removed,
            text: old[i].to_string(),
        });
        i += 1;
    }
    while j < m {
        out.push(DiffLine {
            tag: DiffTag::Added,
            text: new[j].to_string(),
        });
        j += 1;
    }
    out
}

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};

/// 找回密码令牌寿命（Unix 秒）；最小口径取 1 小时，过期令牌不可用于重置。
pub const RESET_TOKEN_TTL_SECS: i64 = 3600;

static RESET_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 生成一次性找回密码令牌：32 位十六进制，RandomState 种子由 OS 随机源注入，
/// 混合单调计数器与高分辨率时钟，避免同进程内重复或可预测。
pub fn new_reset_token() -> String {
    let counter = RESET_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(counter);
    hasher.write_u64(nanos);
    let high = hasher.finish();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(high);
    hasher.write_u64(counter.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let low = hasher.finish();
    format!("{high:016x}{low:016x}")
}

/// 从可信代理链中解析真实客户端 IP。
///
/// 口径：直连地址不在可信清单时，`X-Forwarded-For` 头不可信，直接返回直连地址（防伪造）；
/// 直连地址属于可信代理时，从 XFF 链最右向左跳过可信代理，取第一个不在可信清单的地址；
/// 链为空 / 全为可信代理 / 含非法地址时回退直连地址。可信清单为空则恒为直连地址。
pub fn resolve_client_ip(remote: &str, xff: Option<&str>, trusted: &[String]) -> String {
    let remote = remote.trim().to_string();
    let remote_trusted = trusted.iter().any(|item| item == &remote);
    if !remote_trusted {
        return remote;
    }
    let Some(header) = xff.filter(|value| !value.is_empty()) else {
        return remote;
    };
    for token in header.rsplit(',') {
        let token = token.trim().to_string();
        if token.is_empty() {
            continue;
        }
        if trusted.iter().any(|item| item == &token) {
            continue;
        }
        if token.parse::<IpAddr>().is_ok() {
            return token;
        }
    }
    remote
}

#[cfg(test)]
mod slug_tests {
    use super::{
        DiffTag, InlineTag, SLUG_MAX_LEN, build_post_permalink, diff_inline, diff_lines,
        diff_lines_inline, normalize_path_slug, permalink_slug_from_segments, sanitize_slug,
    };

    #[test]
    fn ascii_alphanumerics_lowercase_and_punctuation_becomes_dash() {
        assert_eq!(
            sanitize_slug("Hello, World! Foo_Bar/Baz"),
            "hello-world-foo-bar-baz"
        );
    }

    #[test]
    fn consecutive_separators_merge_and_trim_edges() {
        assert_eq!(sanitize_slug("  --  a__b  "), "a-b");
        assert_eq!(sanitize_slug("---abc---"), "abc");
    }

    #[test]
    fn latin_diacritics_transliterate_to_ascii() {
        assert_eq!(sanitize_slug("Café ÀÑ Ünï"), "cafe-an-uni");
        assert_eq!(sanitize_slug("Über Å"), "uber-a");
        assert_eq!(sanitize_slug("ÆŒß"), "aeoess");
    }

    #[test]
    fn cyrillic_transliterates_to_ascii() {
        // П-р-и-в-е-т → privet；Щук-а → shchuka，Ё-ж → ezh。
        assert_eq!(sanitize_slug("Привет"), "privet");
        assert_eq!(sanitize_slug("Щука Ёж"), "shchuka-ezh");
        // 硬 / 软音符号不产生字母，相邻元音仍合并。
        assert_eq!(sanitize_slug("съезд"), "sezd");
    }

    #[test]
    fn greek_transliterates_to_ascii() {
        // Θ-ύ-ρ-α → thura；词尾 ς 与带 tonos 元音按基础字母转写。
        assert_eq!(sanitize_slug("Θύρα"), "thura");
        assert_eq!(sanitize_slug("αβγδ ς"), "abgd-s");
        assert_eq!(sanitize_slug("Ψηφιακός"), "psefiakos");
    }

    #[test]
    fn non_ascii_chinese_is_percent_encoded_lowercase() {
        // 「中文」UTF-8 字节：%e4%b8%ad %e6%96%87。
        assert_eq!(sanitize_slug("中文"), "%e4%b8%ad%e6%96%87");
    }

    #[test]
    fn mixed_ascii_and_chinese_keeps_ascii_and_encodes_rest() {
        assert_eq!(sanitize_slug("WP 发布 v2"), "wp-%e5%8f%91%e5%b8%83-v2");
    }

    #[test]
    fn pure_punctuation_yields_empty_slug() {
        assert_eq!(sanitize_slug("--- !@#$ "), "");
    }

    #[test]
    fn overlong_slug_truncates_to_encoded_length_without_broken_triplet() {
        let source = "测".repeat(120); // 单字符 9 字节编码，总长超 200
        let slug = sanitize_slug(&source);
        assert!(slug.len() <= SLUG_MAX_LEN, "长度 {slug:?} 超出上限");
        assert!(!slug.ends_with('%'), "截断不应落在百分号上");
        assert!(!slug.ends_with('-'), "截断末尾不应留连字符");
        // 每个 `%` 后都必须是完整两位十六进制，不得出现半截三元组。
        let mut chars = slug.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                let h1 = chars.next();
                let h2 = chars.next();
                assert!(
                    h1.is_some_and(|c| c.is_ascii_hexdigit())
                        && h2.is_some_and(|c| c.is_ascii_hexdigit()),
                    "存在半截编码三元组：{slug}"
                );
            }
        }
    }

    #[test]
    fn normalize_path_slug_re_encodes_decoded_utf8_to_match_stored_form() {
        // Axum 解码后拿到原始 UTF-8，规范化后应与库内百分号编码形态一致。
        let decoded = "中文";
        assert_eq!(normalize_path_slug(decoded), "%e4%b8%ad%e6%96%87");
    }

    #[test]
    fn already_encoded_slug_is_preserved_and_lowercased() {
        assert_eq!(sanitize_slug("%E4%B8%AD%E6%96%87"), "%e4%b8%ad%e6%96%87");
        assert_eq!(sanitize_slug("a%ZZb"), "a-b");
    }

    #[test]
    fn permalink_postname_structure_uses_slug() {
        let url = build_post_permalink(
            "/%postname%/",
            "http://localhost",
            7,
            "hello-world",
            "2026-01-05 10:00:00",
            "news",
            "duke",
            "topic",
        );
        assert_eq!(url, "http://localhost/hello-world/");
    }

    #[test]
    fn permalink_plain_structure_uses_query_id() {
        assert_eq!(
            build_post_permalink(
                "",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost?p=7"
        );
        assert_eq!(
            build_post_permalink(
                "?p=ID",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost?p=7"
        );
    }

    #[test]
    fn permalink_date_structure_expands_year_month_day_without_padding() {
        let url = build_post_permalink(
            "/%year%/%monthnum%/%day%/%postname%/",
            "http://localhost",
            7,
            "hello-world",
            "2026-01-05 10:00:00",
            "news",
            "duke",
            "topic",
        );
        assert_eq!(url, "http://localhost/2026/1/5/hello-world/");
    }

    #[test]
    fn permalink_empty_slug_falls_back_to_post_id() {
        let url = build_post_permalink(
            "/%postname%/",
            "http://localhost",
            9,
            "",
            "2026-01-05 10:00:00",
            "news",
            "duke",
            "topic",
        );
        assert_eq!(url, "http://localhost/9/");
    }

    #[test]
    fn permalink_custom_year_postname_structure() {
        let url = build_post_permalink(
            "/%year%/%postname%/",
            "http://localhost/",
            3,
            "foo-bar",
            "2026-12-20 09:30:00",
            "news",
            "duke",
            "topic",
        );
        assert_eq!(url, "http://localhost/2026/foo-bar/");
    }

    #[test]
    fn permalink_category_and_author_tags_expand() {
        // 单标签结构：/news/hello-world、/duke/hello-world。
        assert_eq!(
            build_post_permalink(
                "/%category%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost/news/hello-world/"
        );
        assert_eq!(
            build_post_permalink(
                "/%author%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost/duke/hello-world/"
        );
        // 日期 + 分类 + slug，以及四段全标签混排。
        assert_eq!(
            build_post_permalink(
                "/%year%/%category%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost/2026/news/hello-world/"
        );
        assert_eq!(
            build_post_permalink(
                "/%year%/%monthnum%/%author%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "topic",
            ),
            "http://localhost/2026/1/duke/hello-world/"
        );
    }

    #[test]
    fn permalink_category_and_author_fall_back_when_missing() {
        // 分类为空回退 WP 默认分类 slug，作者为空回退占位，避免展开出空段。
        assert_eq!(
            build_post_permalink(
                "/%category%/%author%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "",
                "   ",
                "topic",
            ),
            "http://localhost/uncategorized/author/hello-world/"
        );
    }

    #[test]
    fn permalink_slug_parses_supported_structures() {
        // 日期结构 4 段（生成侧用本地日期，月/日不补零）。
        assert_eq!(
            permalink_slug_from_segments(
                "/%year%/%monthnum%/%day%/%postname%/",
                &["2027", "1", "2", "hello-rust"]
            ),
            Some("hello-rust".to_string())
        );
        // 年 + slug、年 + 月 + slug 也可解析。
        assert_eq!(
            permalink_slug_from_segments("/%year%/%postname%/", &["2027", "hello-rust"]),
            Some("hello-rust".to_string())
        );
        assert_eq!(
            permalink_slug_from_segments(
                "/%year%/%monthnum%/%postname%/",
                &["2027", "12", "hello-rust"]
            ),
            Some("hello-rust".to_string())
        );
        // 字面量前缀参与比对。
        assert_eq!(
            permalink_slug_from_segments("/blog/%postname%/", &["blog", "hello-rust"]),
            Some("hello-rust".to_string())
        );
    }

    #[test]
    fn permalink_slug_parses_category_and_author_segments() {
        // 分类 / 作者段只做非空校验，与生成侧对称。
        assert_eq!(
            permalink_slug_from_segments("/%category%/%postname%/", &["news", "hello-rust"]),
            Some("hello-rust".to_string())
        );
        assert_eq!(
            permalink_slug_from_segments("/%author%/%postname%/", &["duke", "hello-rust"]),
            Some("hello-rust".to_string())
        );
        assert_eq!(
            permalink_slug_from_segments(
                "/%year%/%category%/%postname%/",
                &["2027", "news", "hello-rust"]
            ),
            Some("hello-rust".to_string())
        );
        assert_eq!(
            permalink_slug_from_segments(
                "/%year%/%monthnum%/%author%/%postname%/",
                &["2027", "1", "duke", "hello-rust"]
            ),
            Some("hello-rust".to_string())
        );
        // 五段结构（年 / 月 / 日 / 分类 / slug）同样可解析。
        assert_eq!(
            permalink_slug_from_segments(
                "/%year%/%monthnum%/%day%/%category%/%postname%/",
                &["2027", "1", "2", "news", "hello-rust"]
            ),
            Some("hello-rust".to_string())
        );
    }

    #[test]
    fn permalink_slug_rejects_mismatched_paths() {
        let structure = "/%year%/%monthnum%/%day%/%postname%/";
        // 日期段不是数字。
        assert_eq!(
            permalink_slug_from_segments(structure, &["20x7", "1", "2", "hello"]),
            None
        );
        // 段数不一致。
        assert_eq!(
            permalink_slug_from_segments(structure, &["2027", "1", "2"]),
            None
        );
        // 字面量不匹配。
        assert_eq!(
            permalink_slug_from_segments("/blog/%postname%/", &["news", "hello"]),
            None
        );
        // 未支持标签（%post_id%）与 tag 混排一律不解。
        assert_eq!(permalink_slug_from_segments("/%post_id%/", &["12"]), None);
        // 分类 / 作者段不接受空段；postname 仍必须在末段。
        assert_eq!(
            permalink_slug_from_segments("/%category%/%postname%/", &["", "hello"]),
            None
        );
        assert_eq!(
            permalink_slug_from_segments("/%author%/%postname%/", &["duke", ""]),
            None
        );
        assert_eq!(
            permalink_slug_from_segments("/%category%/%postname%/", &["news"]),
            None
        );
        // Post name 结构与 Plain 结构不走这条解析（分别由 /{slug} 与 ?p=ID 负责）。
        assert_eq!(
            permalink_slug_from_segments("/%postname%/", &["hello"]),
            Some("hello".to_string())
        );
        assert_eq!(permalink_slug_from_segments("", &["hello"]), None);
    }

    #[test]
    fn diff_lines_marks_removed_added_and_same() {
        let old = "第一行\n第二行旧\n第三行";
        let new = "第一行\n第二行新\n第四行";
        let diff = diff_lines(old, new);
        assert_eq!(diff[0].tag, DiffTag::Same);
        assert_eq!(diff[0].text, "第一行");
        let removed: Vec<&str> = diff
            .iter()
            .filter(|d| d.tag == DiffTag::Removed)
            .map(|d| d.text.as_str())
            .collect();
        let added: Vec<&str> = diff
            .iter()
            .filter(|d| d.tag == DiffTag::Added)
            .map(|d| d.text.as_str())
            .collect();
        assert_eq!(removed, vec!["第二行旧", "第三行"]);
        assert_eq!(added, vec!["第二行新", "第四行"]);
    }

    #[test]
    fn diff_lines_identical_text_is_all_same() {
        let diff = diff_lines("a\nb", "a\nb");
        assert!(diff.iter().all(|d| d.tag == DiffTag::Same));
        assert_eq!(diff.len(), 2);
    }

    #[test]
    fn diff_inline_marks_shared_and_changed_chars() {
        let segs = diff_inline("第二行旧内容", "第二行新内容");
        let joined: Vec<(&str, String)> = segs
            .iter()
            .map(|s| match s.tag {
                InlineTag::Same => ("same", s.text.clone()),
                InlineTag::Removed => ("del", s.text.clone()),
                InlineTag::Added => ("ins", s.text.clone()),
            })
            .collect();
        assert_eq!(
            joined,
            vec![
                ("same", "第二行".to_string()),
                ("del", "旧".to_string()),
                ("ins", "新".to_string()),
                ("same", "内容".to_string()),
            ]
        );
    }

    #[test]
    fn diff_lines_inline_pairs_replaced_lines_with_segments() {
        let rich = diff_lines_inline("标题甲\n旧正文", "标题甲\n新正文");
        let removed = rich
            .iter()
            .find(|l| l.tag == DiffTag::Removed)
            .expect("应有删除行");
        let added = rich
            .iter()
            .find(|l| l.tag == DiffTag::Added)
            .expect("应有新增行");
        assert!(removed.segments.iter().any(|s| s.tag == InlineTag::Removed));
        assert!(added.segments.iter().any(|s| s.tag == InlineTag::Added));
        assert!(
            removed
                .segments
                .iter()
                .any(|s| s.tag == InlineTag::Same && s.text == "正文")
        );
    }

    #[test]
    fn diff_lines_handles_empty_inputs() {
        assert!(
            diff_lines("", "新内容")
                .iter()
                .all(|d| d.tag == DiffTag::Added)
        );
        assert!(
            diff_lines("旧内容", "")
                .iter()
                .all(|d| d.tag == DiffTag::Removed)
        );
        assert!(diff_lines("", "").is_empty());
    }
}

#[cfg(test)]
mod client_ip_tests {
    use super::resolve_client_ip;

    #[test]
    fn empty_trusted_list_always_uses_remote() {
        let trusted: Vec<String> = Vec::new();
        assert_eq!(
            resolve_client_ip("203.0.113.9", Some("198.51.100.1"), &trusted),
            "203.0.113.9"
        );
    }

    #[test]
    fn untrusted_remote_ignores_forged_xff() {
        let trusted = vec!["10.0.0.1".to_string()];
        assert_eq!(
            resolve_client_ip("203.0.113.9", Some("198.51.100.1"), &trusted),
            "203.0.113.9"
        );
    }

    #[test]
    fn trusted_remote_picks_leftmost_non_proxy_address() {
        let trusted = vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()];
        // 链最右是可信代理，向左找第一个非可信地址。
        assert_eq!(
            resolve_client_ip("10.0.0.1", Some("203.0.113.5, 10.0.0.2"), &trusted),
            "203.0.113.5"
        );
    }

    #[test]
    fn fully_proxied_chain_falls_back_to_remote() {
        let trusted = vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()];
        assert_eq!(
            resolve_client_ip("10.0.0.1", Some("10.0.0.2, 10.0.0.1"), &trusted),
            "10.0.0.1"
        );
    }

    #[test]
    fn missing_xff_falls_back_to_remote() {
        let trusted = vec!["10.0.0.1".to_string()];
        assert_eq!(resolve_client_ip("10.0.0.1", None, &trusted), "10.0.0.1");
    }

    #[test]
    fn invalid_tokens_are_skipped_in_chain() {
        let trusted = vec!["10.0.0.1".to_string()];
        assert_eq!(
            resolve_client_ip("10.0.0.1", Some("203.0.113.8, not-an-ip"), &trusted),
            "203.0.113.8"
        );
    }
}

#[cfg(test)]
mod gravatar_tests {
    use super::{gravatar_url, normalize_avatar_default};

    #[test]
    fn normalizes_case_and_trim_before_hashing() {
        // md5("user@example.com") 小写十六进制。
        let url = gravatar_url("  User@Example.COM ", 96, "mp");
        assert_eq!(
            url,
            "https://www.gravatar.com/avatar/b58996c504c5638798eb6b511e6f49af?s=96&d=mp&r=g"
        );
    }

    #[test]
    fn empty_email_falls_back_to_selected_default_style() {
        let url = gravatar_url("   ", 48, "identicon");
        assert_eq!(url, "https://www.gravatar.com/avatar/?s=48&d=identicon&r=g");
    }

    #[test]
    fn size_floored_to_one() {
        let url = gravatar_url("a@b.com", 0, "mp");
        assert!(url.contains("s=1"));
    }

    #[test]
    fn normalize_default_style_maps_legacy_mystery_and_rejects_unknown() {
        assert_eq!(normalize_avatar_default("mystery"), "mp");
        assert_eq!(normalize_avatar_default("  Identicon "), "identicon");
        assert_eq!(normalize_avatar_default("robohash"), "robohash");
        assert_eq!(normalize_avatar_default(""), "mp");
        assert_eq!(normalize_avatar_default("custom-local"), "mp");
    }
}

#[cfg(test)]
mod permalink_archive_tests {
    use super::*;

    #[test]
    fn permalink_tag_structure_expands_first_tag_slug() {
        assert_eq!(
            build_post_permalink(
                "/%tag%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "rust-lang",
            ),
            "http://localhost/rust-lang/hello-world/"
        );
        assert_eq!(
            build_post_permalink(
                "/%tag%/%postname%/",
                "http://localhost",
                7,
                "hello-world",
                "2026-01-05 10:00:00",
                "news",
                "duke",
                "",
            ),
            "http://localhost/tag/hello-world/"
        );
    }

    #[test]
    fn permalink_tag_segment_accepts_any_non_empty_value() {
        assert_eq!(
            permalink_slug_from_segments("/%tag%/%postname%/", &["rust-lang", "hello"]),
            Some("hello".to_string())
        );
        assert_eq!(
            permalink_slug_from_segments("/%tag%/%postname%/", &["", "hello"]),
            None
        );
    }

    #[test]
    fn permalink_post_id_structure_resolves_numeric_id() {
        assert_eq!(
            permalink_post_id_from_segments("/archives/%post_id%/", &["archives", "42"]),
            Some(42)
        );
        assert_eq!(
            permalink_post_id_from_segments("/%year%/%post_id%/", &["2027", "42"]),
            Some(42)
        );
        assert_eq!(
            permalink_slug_from_segments("/archives/%post_id%/", &["archives", "42"]),
            None
        );
    }

    #[test]
    fn permalink_post_id_structure_rejects_bad_shapes() {
        assert_eq!(
            permalink_post_id_from_segments("/archives/%post_id%/", &["archives", "x42"]),
            None
        );
        assert_eq!(
            permalink_post_id_from_segments("/archives/%post_id%/", &["archives", "0"]),
            None
        );
        assert_eq!(
            permalink_post_id_from_segments("/archives/%post_id%/", &["wrong", "42"]),
            None
        );
        // `%post_id%` 只在最后一段生效；中间段一律不解析。
        assert_eq!(
            permalink_post_id_from_segments("/%post_id%/archives/", &["42", "archives"]),
            None
        );
        // 与 `%postname%` 混排明确不支持。
        assert_eq!(
            permalink_post_id_from_segments("/%post_id%/%postname%/", &["42", "hello"]),
            None
        );
        assert_eq!(
            permalink_post_id_from_segments("/%postname%/", &["hello"]),
            None
        );
    }

    #[test]
    fn date_archive_parses_year_month_day() {
        assert_eq!(
            date_archive_from_segments(&["2027"]),
            Some(DateArchive {
                year: 2027,
                month: None,
                day: None
            })
        );
        assert_eq!(
            date_archive_from_segments(&["2027", "1"]),
            Some(DateArchive {
                year: 2027,
                month: Some(1),
                day: None
            })
        );
        assert_eq!(
            date_archive_from_segments(&["2027", "01", "02"]),
            Some(DateArchive {
                year: 2027,
                month: Some(1),
                day: Some(2)
            })
        );
    }

    #[test]
    fn date_archive_rejects_invalid_shapes() {
        // 年份必须 4 位；段数超过 3 不视为日期归档。
        assert_eq!(date_archive_from_segments(&["27"]), None);
        assert_eq!(date_archive_from_segments(&["20271"]), None);
        assert_eq!(date_archive_from_segments(&["20x7"]), None);
        assert_eq!(date_archive_from_segments(&[]), None);
        assert_eq!(
            date_archive_from_segments(&["2027", "1", "2", "hello"]),
            None
        );
        // 月 / 日取值越界，以及非闰年 2 月 29 日。
        assert_eq!(date_archive_from_segments(&["2027", "13"]), None);
        assert_eq!(date_archive_from_segments(&["2027", "0"]), None);
        assert_eq!(date_archive_from_segments(&["2027", "2", "30"]), None);
        assert_eq!(date_archive_from_segments(&["2026", "2", "29"]), None);
        assert!(date_archive_from_segments(&["2028", "2", "29"]).is_some());
        assert_eq!(date_archive_from_segments(&["2027", "4", "31"]), None);
    }

    #[test]
    fn date_archive_title_base_path_and_bounds() {
        let year = DateArchive {
            year: 2027,
            month: None,
            day: None,
        };
        assert_eq!(year.title(), "2027 年");
        assert_eq!(year.base_path(), "/2027");
        assert_eq!(
            year.bounds(),
            (
                "2027-01-01 00:00:00".to_string(),
                "2027-12-31 23:59:59".to_string()
            )
        );

        let month = DateArchive {
            year: 2027,
            month: Some(2),
            day: None,
        };
        assert_eq!(month.title(), "2027 年 2 月");
        assert_eq!(month.base_path(), "/2027/2");
        assert_eq!(
            month.bounds(),
            (
                "2027-02-01 00:00:00".to_string(),
                "2027-02-28 23:59:59".to_string()
            )
        );

        let leap = DateArchive {
            year: 2028,
            month: Some(2),
            day: None,
        };
        assert_eq!(leap.bounds().1, "2028-02-29 23:59:59");

        let day = DateArchive {
            year: 2027,
            month: Some(1),
            day: Some(2),
        };
        assert_eq!(day.title(), "2027 年 1 月 2 日");
        assert_eq!(day.base_path(), "/2027/1/2");
        assert_eq!(
            day.bounds(),
            (
                "2027-01-02 00:00:00".to_string(),
                "2027-01-02 23:59:59".to_string()
            )
        );
    }
}
