use chrono::{NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum QueryMode {
    #[default]
    Filename,
    Content,
    Regex,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OnlineFilter {
    /// Include both mounted and remembered offline removable drives (default).
    #[default]
    All,
    /// Only mounted / currently online drives.
    OnlineOnly,
    /// Only offline remembered drives.
    OfflineOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TypeFilter {
    #[default]
    All,
    FilesOnly,
    DirsOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SizeConstraint {
    GreaterThan(u64),
    LessThan(u64),
    AtLeast(u64),
    AtMost(u64),
}

impl SizeConstraint {
    pub fn matches(self, size: u64) -> bool {
        match self {
            Self::GreaterThan(v) => size > v,
            Self::LessThan(v) => size < v,
            Self::AtLeast(v) => size >= v,
            Self::AtMost(v) => size <= v,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FileCategory {
    #[default]
    All,
    Code,
    Documents,
    Config,
    Images,
    Media,
    Archives,
}

impl FileCategory {
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::All => &[],
            Self::Code => &[
                "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "swift",
                "c", "h", "cc", "cpp", "hpp", "cs", "rb", "php", "lua", "zig", "sh", "bash",
                "ps1", "bat", "cmd", "sql", "html", "htm", "css", "scss", "less", "vue", "svelte",
            ],
            Self::Documents => &[
                "pdf", "docx", "doc", "xlsx", "xls", "pptx", "ppt", "md", "markdown", "txt",
                "rtf", "csv", "tsv", "odt", "ods", "odp", "epub",
            ],
            Self::Config => &[
                "json", "jsonc", "toml", "yaml", "yml", "xml", "ini", "cfg", "conf", "env",
                "properties", "plist", "lock",
            ],
            Self::Images => &[
                "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "tif", "tiff", "psd",
                "heic", "avif",
            ],
            Self::Media => &[
                "mp4", "mkv", "avi", "mov", "webm", "wmv", "mp3", "wav", "flac", "ogg", "m4a",
                "aac", "opus",
            ],
            Self::Archives => &[
                "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab", "iso",
            ],
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "all" | "any" => Some(Self::All),
            "code" | "src" | "source" => Some(Self::Code),
            "doc" | "docs" | "document" | "documents" => Some(Self::Documents),
            "cfg" | "conf" | "config" | "configs" => Some(Self::Config),
            "img" | "image" | "images" | "pic" | "photo" => Some(Self::Images),
            "media" | "audio" | "video" => Some(Self::Media),
            "archive" | "archives" | "zip" => Some(Self::Archives),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Code => "Code",
            Self::Documents => "Docs",
            Self::Config => "Config",
            Self::Images => "Images",
            Self::Media => "Media",
            Self::Archives => "Archives",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    #[default]
    Relevance,
    Newest,
    Oldest,
    Largest,
    Smallest,
    NameAsc,
}

impl SortOrder {
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "relevance" | "rel" | "score" => Some(Self::Relevance),
            "newest" | "date" | "recent" | "mtime" => Some(Self::Newest),
            "oldest" => Some(Self::Oldest),
            "largest" | "size" | "biggest" => Some(Self::Largest),
            "smallest" => Some(Self::Smallest),
            "name" | "az" | "alpha" => Some(Self::NameAsc),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Relevance",
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Largest => "Largest",
            Self::Smallest => "Smallest",
            Self::NameAsc => "Name A–Z",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub raw: String,
    pub mode: QueryMode,
    /// Positive terms/phrases that must all match (AND semantics).
    pub terms: Vec<String>,
    /// Negated terms (`-term`) that must NOT match.
    pub exclude_terms: Vec<String>,
    /// Optional regex patterns (`re:...`).
    pub regex_patterns: Vec<String>,
    /// Lowercase extension whitelist (`ext:rs,ts`).
    pub extensions: Vec<String>,
    /// High-level file category (`kind:code|docs|config|images|media|archives`).
    pub category: FileCategory,
    /// Path substring filters (`in:projects`).
    pub path_filters: Vec<String>,
    /// Optional authoritative path-prefix allowlist (normalized keys via `normalize_mcp_key`).
    /// Empty means unrestricted. Used by MCP to push exposed-root filtering into the engine.
    #[serde(default)]
    pub allowed_roots: Vec<String>,
    /// Volume label/id substring filters (`vol:backup`).
    pub volume_filters: Vec<String>,
    pub size_constraints: Vec<SizeConstraint>,
    /// Minimum mtime in Unix ms (`modified:7d`, `after:2026-01-01`).
    pub modified_after_ms: Option<i64>,
    /// Maximum mtime in Unix ms (`before:2026-06-30`, `modified:2026-01-01..2026-06-30`).
    pub modified_before_ms: Option<i64>,
    pub type_filter: TypeFilter,
    pub online_filter: OnlineFilter,
    pub sort_order: SortOrder,
    pub case_sensitive: bool,
    pub limit: usize,
    pub before_context: usize,
    pub after_context: usize,
    pub max_matches_per_file: usize,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            raw: String::new(),
            mode: QueryMode::Filename,
            terms: Vec::new(),
            exclude_terms: Vec::new(),
            regex_patterns: Vec::new(),
            extensions: Vec::new(),
            category: FileCategory::All,
            path_filters: Vec::new(),
            allowed_roots: Vec::new(),
            volume_filters: Vec::new(),
            size_constraints: Vec::new(),
            modified_after_ms: None,
            modified_before_ms: None,
            type_filter: TypeFilter::All,
            online_filter: OnlineFilter::All,
            sort_order: SortOrder::Relevance,
            case_sensitive: false,
            limit: 50,
            before_context: 2,
            after_context: 2,
            max_matches_per_file: 5,
        }
    }
}

impl Query {
    /// Returns effective extension whitelist combining explicit `ext:` and `kind:` category.
    pub fn effective_extensions(&self) -> Vec<String> {
        let mut out = self.extensions.clone();
        if self.category != FileCategory::All {
            for &ext in self.category.extensions() {
                if !out.iter().any(|e| e == ext) {
                    out.push(ext.to_string());
                }
            }
        }
        out
    }

    /// True if any structured filter is narrowing the search even without text terms.
    pub fn has_filters(&self) -> bool {
        !self.extensions.is_empty()
            || self.category != FileCategory::All
            || !self.path_filters.is_empty()
            || !self.volume_filters.is_empty()
            || !self.size_constraints.is_empty()
            || self.modified_after_ms.is_some()
            || self.modified_before_ms.is_some()
            || self.type_filter != TypeFilter::All
    }
    pub fn parse(input: &str) -> Self {
        Self::parse_with_mode(input, QueryMode::Filename)
    }

    pub fn parse_with_mode(input: &str, default_mode: QueryMode) -> Self {
        let mut q = Self {
            raw: input.to_string(),
            mode: default_mode,
            ..Self::default()
        };

        for token in tokenize(input) {
            if token.quoted {
                if !token.value.is_empty() {
                    q.terms.push(token.value);
                }
                continue;
            }

            let raw_tok = token.value;
            if let Some(rest) = raw_tok.strip_prefix("ext:") {
                for ext in rest.split(',').filter(|s| !s.is_empty()) {
                    q.extensions
                        .push(ext.trim_start_matches('.').to_ascii_lowercase());
                }
                continue;
            }
            if let Some(rest) = raw_tok.strip_prefix("in:") {
                if !rest.is_empty() {
                    q.path_filters
                        .push(rest.replace('\\', "/").to_ascii_lowercase());
                }
                continue;
            }
            if let Some(rest) = raw_tok.strip_prefix("vol:") {
                if !rest.is_empty() {
                    q.volume_filters.push(rest.to_ascii_lowercase());
                }
                continue;
            }
            if let Some(rest) = raw_tok.strip_prefix("re:") {
                if !rest.is_empty() {
                    q.regex_patterns.push(rest.to_string());
                    q.mode = QueryMode::Regex;
                }
                continue;
            }
            if let Some(rest) = raw_tok.strip_prefix("size:") {
                let parsed = parse_size_range_or_constraint(rest);
                if !parsed.is_empty() {
                    q.size_constraints.extend(parsed);
                    continue;
                }
            }
            if let Some(rest) = raw_tok
                .strip_prefix("modified:")
                .or_else(|| raw_tok.strip_prefix("date:"))
            {
                if let Some((after_ms, before_ms)) = parse_date_filter(rest) {
                    if let Some(a) = after_ms {
                        q.modified_after_ms = Some(a);
                    }
                    if let Some(b) = before_ms {
                        q.modified_before_ms = Some(b);
                    }
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("after:") {
                if let Some(ms) = parse_iso_date_start(rest).or_else(|| parse_modified_after(rest))
                {
                    q.modified_after_ms = Some(ms);
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("before:") {
                if let Some(ms) = parse_iso_date_end(rest).or_else(|| parse_modified_after(rest)) {
                    q.modified_before_ms = Some(ms);
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("kind:") {
                if let Some(cat) = FileCategory::from_name(rest) {
                    q.category = cat;
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("sort:") {
                if let Some(order) = SortOrder::from_name(rest) {
                    q.sort_order = order;
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("type:") {
                match rest.to_ascii_lowercase().as_str() {
                    "file" | "f" | "files" => {
                        q.type_filter = TypeFilter::FilesOnly;
                        continue;
                    }
                    "dir" | "d" | "folder" | "dirs" | "folders" => {
                        q.type_filter = TypeFilter::DirsOnly;
                        continue;
                    }
                    other => {
                        if let Some(cat) = FileCategory::from_name(other) {
                            q.category = cat;
                            continue;
                        }
                    }
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("online:") {
                match rest.to_ascii_lowercase().as_str() {
                    "only" | "true" | "yes" | "1" => {
                        q.online_filter = OnlineFilter::OnlineOnly;
                        continue;
                    }
                    "offline" | "false" | "no" | "0" => {
                        q.online_filter = OnlineFilter::OfflineOnly;
                        continue;
                    }
                    "all" => {
                        q.online_filter = OnlineFilter::All;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("case:") {
                match rest.to_ascii_lowercase().as_str() {
                    "yes" | "true" | "1" => {
                        q.case_sensitive = true;
                        continue;
                    }
                    "no" | "false" | "0" => {
                        q.case_sensitive = false;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("limit:") {
                if let Ok(n) = rest.parse::<usize>() {
                    q.limit = n.clamp(1, 5000);
                    continue;
                }
            }
            if let Some(rest) = raw_tok.strip_prefix("context:") {
                if let Ok(n) = rest.parse::<usize>() {
                    let clamped = n.min(20);
                    q.before_context = clamped;
                    q.after_context = clamped;
                    continue;
                }
            }
            if let Some(neg) = raw_tok.strip_prefix('-') {
                if !neg.is_empty() {
                    q.exclude_terms.push(neg.to_string());
                    continue;
                }
            }

            if !raw_tok.is_empty() {
                q.terms.push(raw_tok);
            }
        }

        q
    }
}

struct Token {
    value: String,
    quoted: bool,
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes {
                    in_quotes = false;
                    out.push(Token {
                        value: std::mem::take(&mut cur),
                        quoted: true,
                    });
                    was_quoted = false;
                } else {
                    if !cur.is_empty() {
                        out.push(Token {
                            value: std::mem::take(&mut cur),
                            quoted: false,
                        });
                    }
                    in_quotes = true;
                    was_quoted = true;
                }
            }
            '\\' if in_quotes => {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        cur.push(chars.next().unwrap());
                        continue;
                    }
                }
                cur.push(c);
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(Token {
                        value: std::mem::take(&mut cur),
                        quoted: was_quoted,
                    });
                    was_quoted = false;
                }
            }
            _ => cur.push(c),
        }
    }

    if !cur.is_empty() {
        out.push(Token {
            value: cur,
            quoted: was_quoted,
        });
    }

    out
}

pub fn parse_size_range_or_constraint(s: &str) -> Vec<SizeConstraint> {
    let s = s.trim();
    if let Some((left, right)) = s.split_once("..") {
        let mut out = Vec::new();
        if !left.trim().is_empty() {
            if let Some(min_b) = parse_byte_size(left) {
                out.push(SizeConstraint::AtLeast(min_b));
            }
        }
        if !right.trim().is_empty() {
            if let Some(max_b) = parse_byte_size(right) {
                out.push(SizeConstraint::AtMost(max_b));
            }
        }
        return out;
    }
    parse_size_constraint(s).into_iter().collect()
}

pub fn parse_size_constraint(s: &str) -> Option<SizeConstraint> {
    let s = s.trim();
    if let Some(v) = s.strip_prefix(">=") {
        parse_byte_size(v).map(SizeConstraint::AtLeast)
    } else if let Some(v) = s.strip_prefix("<=") {
        parse_byte_size(v).map(SizeConstraint::AtMost)
    } else if let Some(v) = s.strip_prefix('>') {
        parse_byte_size(v).map(SizeConstraint::GreaterThan)
    } else if let Some(v) = s.strip_prefix('<') {
        parse_byte_size(v).map(SizeConstraint::LessThan)
    } else {
        parse_byte_size(s).map(SizeConstraint::AtLeast)
    }
}

pub fn parse_byte_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_str = &s[..split];
    let unit = s[split..].trim();
    let val: f64 = num_str.parse().ok()?;
    let mult: f64 = match unit {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((val * mult) as u64)
}

pub fn parse_date_filter(s: &str) -> Option<(Option<i64>, Option<i64>)> {
    let s = s.trim();
    if let Some((left, right)) = s.split_once("..") {
        let after = if left.trim().is_empty() {
            None
        } else {
            parse_iso_date_start(left).or_else(|| parse_modified_after(left))
        };
        let before = if right.trim().is_empty() {
            None
        } else {
            parse_iso_date_end(right).or_else(|| parse_modified_after(right))
        };
        if after.is_some() || before.is_some() {
            return Some((after, before));
        }
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "today" => {
            let now = Utc::now();
            let start = Utc
                .from_utc_datetime(&now.date_naive().and_hms_opt(0, 0, 0)?)
                .timestamp_millis();
            return Some((Some(start), None));
        }
        "yesterday" => {
            let today = Utc::now().date_naive();
            let yday = today.pred_opt()?;
            let start = Utc
                .from_utc_datetime(&yday.and_hms_opt(0, 0, 0)?)
                .timestamp_millis();
            let end = Utc
                .from_utc_datetime(&yday.and_hms_opt(23, 59, 59)?)
                .timestamp_millis()
                + 999;
            return Some((Some(start), Some(end)));
        }
        _ => {}
    }
    if let Some(ms) = parse_iso_date_start(s) {
        let end = parse_iso_date_end(s);
        return Some((Some(ms), end));
    }
    parse_modified_after(s).map(|ms| (Some(ms), None))
}

/// Parse `YYYY-MM-DD`, `YYYY-MM`, or `YYYY` as UTC start-of-period Unix ms.
pub fn parse_iso_date_start(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).timestamp_millis());
    }
    if s.len() == 7 && s.as_bytes()[4] == b'-' {
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[5..7].parse().ok()?;
        let d = NaiveDate::from_ymd_opt(y, m, 1)?;
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).timestamp_millis());
    }
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        let y: i32 = s.parse().ok()?;
        let d = NaiveDate::from_ymd_opt(y, 1, 1)?;
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).timestamp_millis());
    }
    None
}

/// Parse `YYYY-MM-DD`, `YYYY-MM`, or `YYYY` as UTC end-of-period Unix ms.
pub fn parse_iso_date_end(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(
            Utc.from_utc_datetime(&d.and_hms_opt(23, 59, 59)?)
                .timestamp_millis()
                + 999,
        );
    }
    if s.len() == 7 && s.as_bytes()[4] == b'-' {
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[5..7].parse().ok()?;
        let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
        let next_first = NaiveDate::from_ymd_opt(ny, nm, 1)?;
        return Some(
            Utc.from_utc_datetime(&next_first.and_hms_opt(0, 0, 0)?)
                .timestamp_millis()
                - 1,
        );
    }
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        let y: i32 = s.parse().ok()?;
        let d = NaiveDate::from_ymd_opt(y, 12, 31)?;
        return Some(
            Utc.from_utc_datetime(&d.and_hms_opt(23, 59, 59)?)
                .timestamp_millis()
                + 999,
        );
    }
    None
}

pub fn parse_modified_after(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num: i64 = s[..split].parse().ok()?;
    let unit = &s[split..];
    let secs = match unit {
        "m" | "min" => num * 60,
        "h" | "hr" => num * 3600,
        "d" | "day" | "days" | "" => num * 86_400,
        "w" | "wk" => num * 7 * 86_400,
        "y" | "yr" => num * 365 * 86_400,
        _ => return None,
    };
    Some(Utc::now().timestamp_millis() - secs * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filters_and_phrases() {
        let q = Query::parse(
            r#""tax 2026" invoice ext:pdf,docx in:Documents/Finance size:>500kb -draft online:only vol:backup"#,
        );
        assert_eq!(q.terms, vec!["tax 2026", "invoice"]);
        assert_eq!(q.extensions, vec!["pdf", "docx"]);
        assert_eq!(q.path_filters, vec!["documents/finance"]);
        assert_eq!(q.exclude_terms, vec!["draft"]);
        assert_eq!(q.volume_filters, vec!["backup"]);
        assert_eq!(q.online_filter, OnlineFilter::OnlineOnly);
        assert_eq!(
            q.size_constraints,
            vec![SizeConstraint::GreaterThan(500 * 1024)]
        );
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_byte_size("10kb"), Some(10 * 1024));
        assert_eq!(parse_byte_size("2mb"), Some(2 * 1024 * 1024));
        assert_eq!(
            parse_byte_size("1.5gb"),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
    }

    #[test]
    fn parses_date_ranges_size_ranges_category_and_sort() {
        let q = Query::parse(
            "kind:docs size:100kb..10mb date:2026-01-01..2026-06-30 sort:largest",
        );
        assert_eq!(q.category, FileCategory::Documents);
        assert_eq!(q.sort_order, SortOrder::Largest);
        assert_eq!(
            q.size_constraints,
            vec![
                SizeConstraint::AtLeast(100 * 1024),
                SizeConstraint::AtMost(10 * 1024 * 1024),
            ]
        );
        assert!(q.modified_after_ms.is_some());
        assert!(q.modified_before_ms.is_some());
        assert!(q.modified_after_ms.unwrap() < q.modified_before_ms.unwrap());
        assert!(q.effective_extensions().iter().any(|e| e == "pdf"));
    }
}
