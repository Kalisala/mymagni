//! K7: Automatic document labeling & Knowledge Map graph builder.
//!
//! Turns any indexed folder (Markdown, PDF, Office, TXT, code — even with zero manual `#tags`
//! or `[[wikilinks]]`) into a connected, labeled Knowledge Map:
//! 1. **Auto-labeling** (fast, local, multilingual EN + CJK TF-IDF keyphrase extraction with
//!    title/heading boosting), cached in `<data>/auto_labels.json` and optionally refined by an
//!    LLM (K6). Never modifies user files.
//! 2. **Three connection layers**:
//!    - Explicit `[[wikilinks]]` / `[md](links)` from K1 (`GraphEdgeKind::Link`)
//!    - Topic/Tag hub nodes (`GraphNodeKind::Topic` + `GraphEdgeKind::Tag`) merging auto-labels,
//!      frontmatter tags, and K3 user tags
//!    - Content similarity edges (`GraphEdgeKind::Similar`) using K4 semantic vectors when
//!      available, or instant TF-IDF cosine similarity otherwise
//! 3. **Community clustering** (weighted Label Propagation) so related constellations share a
//!    cohesive palette on the map.

use crate::manager::IndexManager;
use crate::semantic::vectors::under_prefix;
use anyhow::{Result, anyhow};
use magni_core::{
    FileRecord, GraphEdge, GraphEdgeKind, GraphNode, GraphNodeKind, KnowledgeMapOptions,
    KnowledgeMapResponse, KnowledgeMapStats, LinkTarget, VolumeId, VolumeInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

/// Prose/knowledge file extensions prioritized on the Knowledge Map.
const PROSE_EXTS: &[&str] = &[
    "md", "markdown", "mdx", "txt", "text", "org", "rst", "adoc", "pdf", "docx", "xlsx", "pptx",
    "html", "htm",
];

const CODE_EXTS: &[&str] = &[
    "rs", "py", "ts", "tsx", "js", "jsx", "go", "java", "kt", "c", "cpp", "h", "hpp", "cs", "rb",
    "php", "swift", "toml", "yaml", "yml", "json", "xml", "sql", "sh", "ps1",
];

/// Max characters read per file for fast auto-labeling.
const LABEL_TEXT_BUDGET_CHARS: usize = 16_000;
/// Number of auto-extracted labels kept per document.
const LABELS_PER_DOC: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDocLabels {
    size: u64,
    mtime_ms: i64,
    labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default)]
    ai_refined: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AutoLabelCache {
    /// Keyed by normalized lowercase `volume_id::rel_path`.
    entries: HashMap<String, CachedDocLabels>,
}

impl AutoLabelCache {
    fn path(data_dir: &Path) -> std::path::PathBuf {
        data_dir.join("auto_labels.json")
    }

    fn load(data_dir: &Path) -> Self {
        std::fs::read(Self::path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, data_dir: &Path) -> Result<()> {
        let p = Self::path(data_dir);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self)?)?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    }
}

fn cache_key(vid: &VolumeId, rel: &str) -> String {
    format!("{}::{}", vid.0, rel.to_lowercase())
}

fn file_ext(rel: &str) -> Option<String> {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rfind('.').map(|d| name[d + 1..].to_ascii_lowercase())
}

fn file_stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rfind('.')
        .map(|d| &name[..d])
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

fn is_hidden_path(rel: &str) -> bool {
    rel.split('/').any(|c| c.starts_with('.') && c.len() > 1)
}

fn classify_file(rel: &str) -> Option<GraphNodeKind> {
    if is_hidden_path(rel) {
        return None;
    }
    let ext = file_ext(rel)?;
    if PROSE_EXTS.contains(&ext.as_str()) {
        Some(GraphNodeKind::Document)
    } else if CODE_EXTS.contains(&ext.as_str()) {
        Some(GraphNodeKind::Code)
    } else {
        None
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn is_en_stopword(w: &str) -> bool {
    matches!(
        w,
        "the" | "and" | "for" | "that" | "this" | "with" | "from" | "are" | "was" | "were"
            | "have" | "has" | "had" | "not" | "but" | "you" | "your" | "our" | "their" | "they"
            | "she" | "his" | "her" | "its" | "can" | "will" | "would" | "could" | "should"
            | "about" | "into" | "over" | "after" | "before" | "between" | "under" | "through"
            | "during" | "also" | "more" | "most" | "some" | "such" | "only" | "other" | "than"
            | "then" | "them" | "these" | "those" | "there" | "here" | "when" | "where" | "which"
            | "while" | "who" | "what" | "how" | "why" | "all" | "any" | "each" | "both" | "few"
            | "very" | "just" | "like" | "make" | "made" | "use" | "used" | "using" | "see"
            | "may" | "might" | "must" | "does" | "did" | "done" | "been" | "being" | "one"
            | "two" | "three" | "new" | "now" | "well" | "way" | "even" | "back" | "still"
            | "http" | "https" | "www" | "com" | "org" | "net" | "html" | "page" | "slide"
            | "sheet" | "true" | "false" | "null" | "none" | "todo" | "note" | "notes" | "file"
            | "files" | "pub" | "let" | "const" | "return" | "self" | "impl" | "struct" | "enum"
            | "match" | "else" | "import" | "def" | "class" | "function" | "var"
    )
}

fn is_cjk_stopword(w: &str) -> bool {
    matches!(
        w,
        "我們" | "你們" | "他們" | "這個" | "那個" | "這些" | "那些" | "可以" | "可能" | "因為"
            | "所以" | "如果" | "但是" | "而且" | "以及" | "或者" | "一個" | "一種" | "沒有"
            | "已經" | "就是" | "不是" | "進行" | "相關" | "使用" | "提供" | "以上" | "以下"
            | "透過" | "並且" | "需要" | "應該" | "目前" | "同時" | "其中" | "其他" | "如何"
            | "什麼" | "這樣" | "那樣" | "非常" | "比較" | "主要" | "部分" | "方面" | "情況"
            | "問題" | "方式" | "內容" | "資料" | "系統" | "文件" | "筆記" | "包含" | "包括"
            | "具有" | "對於" | "關於" | "之後" | "之前" | "時候" | "開始" | "結束" | "完成"
            | "喜歡" | "覺得" | "認為" | "知道" | "希望"
    )
}

fn labels_overlap(a: &str, b: &str) -> bool {
    if a.contains(b) || b.contains(a) {
        return true;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.len() >= 2 && bc.len() >= 2 && is_cjk(ac[0]) && is_cjk(bc[0]) {
        if ac.last() == bc.first() || bc.last() == ac.first() {
            return true;
        }
    }
    false
}

/// Extract weighted candidate topic terms (English words + CJK 2-grams/3-grams) from text.
pub fn extract_weighted_terms(title: &str, text: &str) -> HashMap<String, f32> {
    let mut tf: HashMap<String, f32> = HashMap::new();
    let mut add_chunk = |s: &str, weight: f32| {
        // 1. Latin / alphanumeric words
        let mut word = String::new();
        for c in s.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                word.push(c.to_ascii_lowercase());
            } else if !word.is_empty() {
                let clean = word.trim_matches(|ch| ch == '-' || ch == '_');
                let has_alpha = clean.chars().any(|ch| ch.is_ascii_alphabetic());
                if has_alpha && clean.len() >= 3 && clean.len() <= 24 && !is_en_stopword(clean) {
                    *tf.entry(clean.to_string()).or_insert(0.0) += weight;
                }
                word.clear();
            }
        }
        // 2. CJK contiguous runs → 2-grams (and 3-grams when the run is short/clean)
        let mut run: Vec<char> = Vec::new();
        for c in s.chars().chain(std::iter::once(' ')) {
            if is_cjk(c) {
                run.push(c);
            } else if !run.is_empty() {
                if run.len() >= 2 {
                    for (idx, win) in run.windows(2).enumerate() {
                        let g: String = win.iter().collect();
                        if !is_cjk_stopword(&g) && !g.chars().all(|ch| ch == win[0]) {
                            // Slight bonus for run-edge / even-aligned 2-grams so 4-char compounds
                            // like `季度財報` favor `季度` + `財報` over the straddling `度財`.
                            let align = if idx % 2 == 0 || idx + 2 == run.len() {
                                1.04
                            } else {
                                1.0
                            };
                            *tf.entry(g).or_insert(0.0) += weight * align;
                        }
                    }
                    // Short 3-char phrases are often exact concepts (e.g. 知識庫, 資料庫).
                    if run.len() == 3 {
                        let g: String = run.iter().collect();
                        if !is_cjk_stopword(&g) {
                            *tf.entry(g).or_insert(0.0) += weight * 1.15;
                        }
                    }
                }
                run.clear();
            }
        }
    };

    // Title / filename stem gets strong weight.
    add_chunk(title, 3.0);

    // Strip YAML frontmatter when present and scan text up to char budget.
    let body = strip_frontmatter(text);
    let limited = match body.char_indices().nth(LABEL_TEXT_BUDGET_CHARS) {
        Some((b, _)) => &body[..b],
        None => body,
    };
    let mut in_fence = false;
    for line in limited.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() {
            continue;
        }
        // Skip anchor markers like `[Page 3]`
        if t.starts_with('[') && t.ends_with(']') {
            continue;
        }
        if t.starts_with('#') {
            let h = t.trim_start_matches('#').trim();
            add_chunk(h, 2.4);
        } else {
            add_chunk(t, 1.0);
        }
    }

    // Dampen raw counts with `1 + ln(tf)` so a single repeated word doesn't crowd out other topics.
    for v in tf.values_mut() {
        *v = 1.0 + v.ln().max(0.0);
    }
    tf
}

fn strip_frontmatter(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else {
        return text;
    };
    if let Some(end) = rest.find("\n---") {
        let after = &rest[end + 4..];
        after.strip_prefix('\n').or_else(|| after.strip_prefix("\r\n")).unwrap_or(after)
    } else {
        text
    }
}

/// Extract a crisp 1-line summary (first meaningful prose sentence or heading).
pub fn extract_summary(text: &str) -> Option<String> {
    let body = strip_frontmatter(text);
    let mut in_fence = false;
    let mut first_heading: Option<String> = None;
    for line in body.lines().take(60) {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || (t.starts_with('[') && t.ends_with(']')) {
            continue;
        }
        if t.starts_with('#') {
            let h = t.trim_start_matches('#').trim();
            if !h.is_empty() && first_heading.is_none() {
                first_heading = Some(truncate_chars(h, 140));
            }
            continue;
        }
        // Skip markdown bullet lists of bare wikilinks like `- [[foo]]`
        let stripped = t.trim_start_matches(['-', '*', '>', ' ']);
        if stripped.is_empty() || (stripped.starts_with("[[") && stripped.ends_with("]]")) {
            continue;
        }
        if stripped.chars().any(|c| c.is_alphanumeric()) {
            return Some(truncate_chars(stripped, 140));
        }
    }
    first_heading
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((b, _)) => format!("{}…", &s[..b]),
        None => s.to_string(),
    }
}

struct DocCandidate {
    volume_id: VolumeId,
    record: FileRecord,
    kind: GraphNodeKind,
    full_path: String,
    title: String,
    tf: HashMap<String, f32>,
    tfidf: HashMap<String, f32>,
    tfidf_norm: f32,
    auto_labels: Vec<String>,
    manual_tags: Vec<String>,
    summary: Option<String>,
    ai_refined: bool,
    sem_vec: Option<Vec<f32>>,
}

impl IndexManager {
    /// Persist user-accepted or AI-refined auto-labels and 1-line summary for a file (never writes
    /// to the user's file; stored in `<data>/auto_labels.json`).
    pub fn set_auto_labels(
        &self,
        path: &Path,
        labels: Vec<String>,
        summary: Option<String>,
        ai_refined: bool,
    ) -> Result<()> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let rec = {
            let guard = self.partitions.read();
            guard
                .get(&info.id)
                .and_then(|p| p.lookup(&rel))
                .ok_or_else(|| anyhow!("{} is not in the index", path.display()))?
        };
        let clean: Vec<String> = labels
            .into_iter()
            .map(|l| l.trim().trim_start_matches('#').to_lowercase())
            .filter(|l| !l.is_empty())
            .fold(Vec::new(), |mut acc, l| {
                if !acc.contains(&l) {
                    acc.push(l);
                }
                acc
            });
        let mut cache = AutoLabelCache::load(self.data_dir());
        cache.entries.insert(
            cache_key(&info.id, &rec.rel_path),
            CachedDocLabels {
                size: rec.size,
                mtime_ms: rec.mtime_ms,
                labels: clean,
                summary: summary.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                ai_refined,
            },
        );
        cache.save(self.data_dir())
    }

    /// Build the K7 Knowledge Map: auto-labels documents, creates Topic/Tag hubs, wires explicit
    /// links + content similarity edges, and clusters communities for visualization.
    pub fn knowledge_map(&self, opts: &KnowledgeMapOptions) -> Result<KnowledgeMapResponse> {
        let start = Instant::now();
        let max_nodes = opts.max_nodes.clamp(10, 2000);

        // Optional scope filter
        let scope_filter: Option<(VolumeId, String)> = match &opts.scope {
            Some(p) => Some(
                self.locate(p)
                    .map(|(info, rel)| (info.id, rel))
                    .ok_or_else(|| {
                        anyhow!("{} is not inside an indexed folder or drive", p.display())
                    })?,
            ),
            None => None,
        };

        // 1. Gather candidate files (prose documents first, then code files up to max_nodes).
        let mut prose_recs: Vec<(VolumeInfo, FileRecord, GraphNodeKind)> = Vec::new();
        let mut code_recs: Vec<(VolumeInfo, FileRecord, GraphNodeKind)> = Vec::new();
        {
            let guard = self.partitions.read();
            for (vid, part) in guard.iter() {
                if let Some((svid, _)) = &scope_filter {
                    if vid != svid {
                        continue;
                    }
                }
                for rec in part.export_records() {
                    if rec.is_dir {
                        continue;
                    }
                    if let Some((_, sprefix)) = &scope_filter {
                        if !under_prefix(&rec.rel_path, sprefix) {
                            continue;
                        }
                    }
                    match classify_file(&rec.rel_path) {
                        Some(GraphNodeKind::Document) => {
                            prose_recs.push((part.info.clone(), rec, GraphNodeKind::Document));
                        }
                        Some(GraphNodeKind::Code) => {
                            code_recs.push((part.info.clone(), rec, GraphNodeKind::Code));
                        }
                        _ => {}
                    }
                }
            }
        }
        // Prefer most recently modified documents when capping a huge corpus.
        prose_recs.sort_by(|a, b| b.1.mtime_ms.cmp(&a.1.mtime_ms));
        code_recs.sort_by(|a, b| b.1.mtime_ms.cmp(&a.1.mtime_ms));

        let mut selected = Vec::with_capacity(max_nodes);
        for item in prose_recs {
            if selected.len() >= max_nodes {
                break;
            }
            selected.push(item);
        }
        // Fill remaining budget with code files only if prose docs didn't already fill the map.
        if selected.len() < max_nodes.min(200) {
            for item in code_recs {
                if selected.len() >= max_nodes.min(200) {
                    break;
                }
                selected.push(item);
            }
        }

        // 2. Load cached auto-labels, extract terms for uncached/rebuilt docs + similarity.
        let mut cache = AutoLabelCache::load(self.data_dir());
        let mut cache_dirty = false;
        let mut docs: Vec<DocCandidate> = Vec::with_capacity(selected.len());
        let mut df: HashMap<String, usize> = HashMap::new();

        for (info, rec, kind) in selected {
            let full_path = info.resolve_path(&rec.rel_path);
            let title = file_stem(&rec.rel_path).to_string();
            let ck = cache_key(&info.id, &rec.rel_path);
            let cached = (!opts.rebuild_labels)
                .then(|| cache.entries.get(&ck))
                .flatten()
                .filter(|c| c.size == rec.size && c.mtime_ms == rec.mtime_ms)
                .cloned();

            let sem_vec = self.semantic_file_vector(&info.id, &rec.rel_path);
            // We need term frequencies either to compute fresh auto-labels OR for TF-IDF similarity
            // when semantic vectors are absent.
            let need_text = cached.is_none() || (opts.include_similar && sem_vec.is_none());
            let mut tf = HashMap::new();
            let mut extracted_summary = None;
            if need_text {
                if let Some(text) = self.document_text(&info, &rec) {
                    tf = extract_weighted_terms(&title, &text);
                    if cached.is_none() {
                        extracted_summary = extract_summary(&text);
                    }
                }
            }
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }

            // Collect manual + frontmatter tags from K1/K3.
            let mut manual_tags = Vec::new();
            if let Ok(a) = self.annotations(Path::new(&full_path)) {
                for t in a.tags.into_iter().chain(a.file_tags) {
                    let norm = t.trim().trim_start_matches('#').to_lowercase();
                    if !norm.is_empty() && !manual_tags.contains(&norm) {
                        manual_tags.push(norm);
                    }
                }
            }

            let (auto_labels, summary, ai_refined) = match cached {
                Some(c) => (c.labels, c.summary, c.ai_refined),
                None => (Vec::new(), extracted_summary, false),
            };

            docs.push(DocCandidate {
                volume_id: info.id.clone(),
                record: rec,
                kind,
                full_path,
                title,
                tf,
                tfidf: HashMap::new(),
                tfidf_norm: 0.0,
                auto_labels,
                manual_tags,
                summary,
                ai_refined,
                sem_vec,
            });
        }

        // 3. Score corpus TF-IDF, assign auto-labels where missing, and cache them.
        let total_docs = docs.len();
        let n_docs = total_docs.max(1) as f32;
        let mut auto_labeled_files = 0usize;
        for doc in &mut docs {
            if !doc.tf.is_empty() {
                let mut norm_sq = 0.0f32;
                let mut scored: Vec<(String, f32)> = Vec::with_capacity(doc.tf.len());
                for (term, &w) in &doc.tf {
                    let doc_freq = *df.get(term).unwrap_or(&1) as f32;
                    // On larger corpora (>12 docs), suppress ultra-ubiquitous words (>75% of files).
                    if total_docs >= 12 && doc_freq / n_docs > 0.75 {
                        continue;
                    }
                    let idf = ((n_docs + 1.0) / (doc_freq + 1.0)).ln() + 1.0;
                    let s = w * idf;
                    norm_sq += s * s;
                    scored.push((term.clone(), s));
                }
                doc.tfidf_norm = norm_sq.sqrt();
                for (t, s) in &scored {
                    doc.tfidf.insert(t.clone(), *s);
                }
                if doc.auto_labels.is_empty() && !doc.ai_refined {
                    // Prefer terms that also connect to at least one other doc (df >= 2) with a
                    // small cohesion boost so topic hubs emerge naturally!
                    scored.sort_by(|a, b| {
                        let ba = if *df.get(&a.0).unwrap_or(&1) >= 2 { 1.35 } else { 1.0 };
                        let bb = if *df.get(&b.0).unwrap_or(&1) >= 2 { 1.35 } else { 1.0 };
                        (b.1 * bb).total_cmp(&(a.1 * ba)).then_with(|| a.0.cmp(&b.0))
                    });
                    let mut picked: Vec<String> = Vec::new();
                    for (term, _) in scored {
                        if doc.manual_tags.contains(&term) {
                            continue;
                        }
                        // Avoid substrings or boundary-straddling CJK bigrams (e.g. `度財`
                        // when `季度` or `財報` is already selected).
                        if picked.iter().any(|p| labels_overlap(p, &term)) {
                            continue;
                        }
                        picked.push(term);
                        if picked.len() >= LABELS_PER_DOC {
                            break;
                        }
                    }
                    // Fallback: use immediate parent folder name if document had almost no extractable words.
                    if picked.is_empty() {
                        if let Some(folder) = doc
                            .record
                            .rel_path
                            .rsplit('/')
                            .nth(1)
                            .map(|s| s.trim().to_lowercase())
                            .filter(|s| s.len() >= 2)
                        {
                            picked.push(folder);
                        }
                    }
                    doc.auto_labels = picked.clone();
                    cache.entries.insert(
                        cache_key(&doc.volume_id, &doc.record.rel_path),
                        CachedDocLabels {
                            size: doc.record.size,
                            mtime_ms: doc.record.mtime_ms,
                            labels: picked,
                            summary: doc.summary.clone(),
                            ai_refined: false,
                        },
                    );
                    cache_dirty = true;
                }
            }
            if !doc.auto_labels.is_empty() {
                auto_labeled_files += 1;
            }
        }
        if cache_dirty {
            let _ = cache.save(self.data_dir());
        }

        // 4. Build graph nodes for documents.
        let mut nodes: Vec<GraphNode> = Vec::with_capacity(docs.len() + 64);
        let mut path_to_node: HashMap<String, u32> = HashMap::with_capacity(docs.len());
        for doc in &docs {
            let id = nodes.len() as u32;
            path_to_node.insert(doc.full_path.replace('\\', "/").to_lowercase(), id);
            nodes.push(GraphNode {
                id,
                kind: doc.kind,
                label: doc.title.clone(),
                full_path: Some(doc.full_path.clone()),
                rel_path: Some(doc.record.rel_path.clone()),
                volume_id: Some(doc.volume_id.clone()),
                cluster: id,
                degree: 0,
                auto_labels: doc.auto_labels.clone(),
                manual_tags: doc.manual_tags.clone(),
                summary: doc.summary.clone(),
                ai_refined: doc.ai_refined,
            });
        }
        let doc_count = nodes.len();

        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut seen_edges: HashSet<(u32, u32, GraphEdgeKind)> = HashSet::new();
        let mut push_edge = |a: u32, b: u32, kind: GraphEdgeKind, weight: f32| -> bool {
            if a == b {
                return false;
            }
            let (u, v) = if a < b { (a, b) } else { (b, a) };
            if seen_edges.insert((u, v, kind)) {
                edges.push(GraphEdge {
                    source: u,
                    target: v,
                    kind,
                    weight,
                });
                true
            } else {
                false
            }
        };

        let mut link_edges = 0usize;
        let mut tag_edges = 0usize;
        let mut similar_edges = 0usize;

        // 5. Layer 1: Explicit K1 `[[wikilinks]]` & `[md](links)`.
        if opts.include_links {
            for (idx, doc) in docs.iter().enumerate() {
                if let Ok(out) = self.outlinks(Path::new(&doc.full_path)) {
                    for l in out.links {
                        if let LinkTarget::Resolved { full_path, .. } = l.target {
                            let key = full_path.replace('\\', "/").to_lowercase();
                            if let Some(&target_id) = path_to_node.get(&key) {
                                if push_edge(idx as u32, target_id, GraphEdgeKind::Link, 1.0) {
                                    link_edges += 1;
                                }
                            }
                        }
                    }
                }
            }
        }

        // 6. Layer 2: Topic / Tag hub nodes (shared manual tags + auto-labels → dandelion hubs!).
        let mut topic_nodes = 0usize;
        if opts.include_topics {
            let mut topic_members: BTreeMap<String, Vec<(u32, bool)>> = BTreeMap::new();
            for (idx, doc) in docs.iter().enumerate() {
                let mut seen_for_doc: BTreeSet<String> = BTreeSet::new();
                for t in &doc.manual_tags {
                    if seen_for_doc.insert(t.clone()) {
                        topic_members.entry(t.clone()).or_default().push((idx as u32, true));
                    }
                }
                for l in &doc.auto_labels {
                    if seen_for_doc.insert(l.clone()) {
                        topic_members.entry(l.clone()).or_default().push((idx as u32, false));
                    }
                }
            }
            // Keep topics shared by >= 2 documents (or manual tags even on 1 doc if small vault),
            // capped at the top 80 hubs so the map stays crisp and readable.
            let mut hubs: Vec<(String, Vec<(u32, bool)>)> = topic_members
                .into_iter()
                .filter(|(_, members)| {
                    members.len() >= 2
                        || (doc_count <= 8 && members.iter().any(|&(_, manual)| manual))
                })
                .collect();
            hubs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
            hubs.truncate(80);

            for (topic, members) in hubs {
                let hub_id = nodes.len() as u32;
                nodes.push(GraphNode {
                    id: hub_id,
                    kind: GraphNodeKind::Topic,
                    label: format!("#{topic}"),
                    full_path: None,
                    rel_path: None,
                    volume_id: None,
                    cluster: hub_id,
                    degree: 0,
                    auto_labels: Vec::new(),
                    manual_tags: Vec::new(),
                    summary: Some(format!("{} document(s)", members.len())),
                    ai_refined: false,
                });
                topic_nodes += 1;
                for (doc_id, is_manual) in members {
                    if push_edge(
                        doc_id,
                        hub_id,
                        GraphEdgeKind::Tag,
                        if is_manual { 0.9 } else { 0.7 },
                    ) {
                        tag_edges += 1;
                    }
                }
            }
        }

        // 7. Layer 3: Content-to-content similarity edges (K4 semantic vectors, else TF-IDF cosine).
        let sem_count = docs.iter().filter(|d| d.sem_vec.is_some()).count();
        let used_semantic_vectors = sem_count >= 2;
        if opts.include_similar && doc_count >= 2 {
            // Pairwise top-K neighbours (fast for <= 800 docs; ~1-5 ms in Rust).
            let k_nn = 3usize;
            let sem_thresh = opts.min_similarity.unwrap_or(0.81);
            let tfidf_thresh = opts.min_similarity.unwrap_or(0.15);

            for i in 0..doc_count {
                let mut best: Vec<(usize, f32)> = Vec::new();
                for j in 0..doc_count {
                    if i == j {
                        continue;
                    }
                    let sim = if let (Some(va), Some(vb)) = (&docs[i].sem_vec, &docs[j].sem_vec) {
                        let d = dot(va, vb);
                        (d >= sem_thresh).then_some(d)
                    } else if docs[i].tfidf_norm > 0.0 && docs[j].tfidf_norm > 0.0 {
                        let d = sparse_cosine(
                            &docs[i].tfidf,
                            docs[i].tfidf_norm,
                            &docs[j].tfidf,
                            docs[j].tfidf_norm,
                        );
                        (d >= tfidf_thresh).then_some(d)
                    } else {
                        None
                    };
                    if let Some(score) = sim {
                        best.push((j, score));
                    }
                }
                best.sort_by(|a, b| b.1.total_cmp(&a.1));
                for (j, score) in best.into_iter().take(k_nn) {
                    if push_edge(i as u32, j as u32, GraphEdgeKind::Similar, score) {
                        similar_edges += 1;
                    }
                }
            }
        }

        // 8. Compute degrees + Label Propagation community clustering.
        for e in &edges {
            nodes[e.source as usize].degree += 1;
            nodes[e.target as usize].degree += 1;
        }
        assign_communities(&mut nodes, &edges);

        // 9. Optionally drop orphan nodes (re-indexing IDs cleanly).
        if !opts.include_orphans {
            let mut remap: HashMap<u32, u32> = HashMap::new();
            let mut kept_nodes = Vec::new();
            for mut n in nodes {
                if n.degree > 0 {
                    let new_id = kept_nodes.len() as u32;
                    remap.insert(n.id, new_id);
                    n.id = new_id;
                    kept_nodes.push(n);
                }
            }
            let kept_edges: Vec<GraphEdge> = edges
                .into_iter()
                .filter_map(|mut e| {
                    e.source = *remap.get(&e.source)?;
                    e.target = *remap.get(&e.target)?;
                    Some(e)
                })
                .collect();
            nodes = kept_nodes;
            edges = kept_edges;
        }

        Ok(KnowledgeMapResponse {
            nodes,
            edges,
            stats: KnowledgeMapStats {
                total_files: doc_count,
                auto_labeled_files,
                topic_nodes,
                link_edges,
                tag_edges,
                similar_edges,
                used_semantic_vectors,
                elapsed_ms: start.elapsed().as_millis() as u64,
            },
        })
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn sparse_cosine(
    a: &HashMap<String, f32>,
    norm_a: f32,
    b: &HashMap<String, f32>,
    norm_b: f32,
) -> f32 {
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut sum = 0.0f32;
    for (k, &v) in small {
        if let Some(&v2) = big.get(k) {
            sum += v * v2;
        }
    }
    sum / (norm_a * norm_b)
}

/// Deterministic weighted Label Propagation for visual community coloring.
fn assign_communities(nodes: &mut [GraphNode], edges: &[GraphEdge]) {
    let n = nodes.len();
    if n == 0 {
        return;
    }
    let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
    for e in edges {
        let w = match e.kind {
            GraphEdgeKind::Link => 1.5,
            GraphEdgeKind::Tag => 1.2,
            GraphEdgeKind::Similar => e.weight.max(0.5),
        };
        adj[e.source as usize].push((e.target as usize, w));
        adj[e.target as usize].push((e.source as usize, w));
    }
    let mut labels: Vec<u32> = (0..n as u32).collect();
    for _ in 0..10 {
        let mut changed = false;
        for i in 0..n {
            if adj[i].is_empty() {
                continue;
            }
            let mut weights: HashMap<u32, f32> = HashMap::new();
            for &(nb, w) in &adj[i] {
                *weights.entry(labels[nb]).or_insert(0.0) += w;
            }
            if let Some((&best_lbl, _)) = weights
                .iter()
                .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)))
            {
                if best_lbl != labels[i] {
                    labels[i] = best_lbl;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    // Compact community IDs into 0..K ordered by community size (largest cluster = 0).
    let mut sizes: HashMap<u32, usize> = HashMap::new();
    for &l in &labels {
        *sizes.entry(l).or_insert(0) += 1;
    }
    let mut order: Vec<(u32, usize)> = sizes.into_iter().collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let remap: HashMap<u32, u32> = order
        .into_iter()
        .enumerate()
        .map(|(idx, (old, _))| (old, idx as u32))
        .collect();
    for (node, lbl) in nodes.iter_mut().zip(labels) {
        node.cluster = *remap.get(&lbl).unwrap_or(&0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{DriveKind, FilesystemKind, VolumeInfo};

    fn folder_vol(root: &Path) -> VolumeInfo {
        VolumeInfo {
            id: VolumeId("test-k7".into()),
            label: "vault".into(),
            serial_number: None,
            mount_point: Some(root.to_path_buf()),
            last_mount_point: root.to_path_buf(),
            filesystem: FilesystemKind::Ntfs,
            drive_kind: DriveKind::Fixed,
            online: true,
            indexed_files: 0,
            last_indexed_ms: 0,
        }
    }

    #[test]
    fn auto_labels_and_connects_untagged_multilingual_docs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();

        // Notice: NO manual #tags, NO [[wikilinks]], NO .obsidian folder!
        std::fs::write(
            root.join("q3_finance.md"),
            "# 季度財務報告\n\n本季營收成長 12%，企業客戶訂單帶動毛利提升。\n",
        )
        .unwrap();
        std::fs::write(
            root.join("q4_forecast.md"),
            "# 季度財務預測\n\n預估企業客戶訂單持續推升營收成長。\n",
        )
        .unwrap();
        std::fs::write(
            root.join("rust_gpu.md"),
            "# GPUI Rendering Pipeline\n\nVulkan and DirectX quad batching keeps desktop rendering fast.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("dx11_notes.md"),
            "# DirectX Shader Notes\n\nQuad batching and GPU rendering pipelines minimize draw calls.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lonely_recipe.txt"),
            "Banana pancake recipe with cinnamon butter and maple syrup.\n",
        )
        .unwrap();

        let mgr = IndexManager::new(data.clone());
        let vol = folder_vol(&root);
        let records: Vec<FileRecord> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| {
                let meta = e.metadata().unwrap();
                FileRecord {
                    rel_path: e.file_name().to_string_lossy().into_owned(),
                    size: meta.len(),
                    mtime_ms: 1000,
                    is_dir: false,
                }
            })
            .collect();
        mgr.upsert_volume_scan(vol, records, true).unwrap();

        let map = mgr.knowledge_map(&KnowledgeMapOptions::default()).unwrap();
        assert_eq!(map.stats.total_files, 5);
        assert_eq!(map.stats.auto_labeled_files, 5);
        assert!(map.stats.topic_nodes >= 2, "should form topic hubs: {:?}", map.stats);
        assert!(map.stats.tag_edges >= 4, "docs should connect to shared topic hubs");
        assert!(map.stats.similar_edges >= 2, "similar pairs should connect via TF-IDF");

        // Finance pair should end up in the same cluster and separate from the GPU pair.
        let cluster_of = |name: &str| {
            map.nodes
                .iter()
                .find(|n| n.label == name)
                .map(|n| n.cluster)
                .unwrap()
        };
        assert_eq!(cluster_of("q3_finance"), cluster_of("q4_forecast"));
        assert_eq!(cluster_of("rust_gpu"), cluster_of("dx11_notes"));
        assert_ne!(cluster_of("q3_finance"), cluster_of("rust_gpu"));

        // AI-refined labels persist and take precedence over auto-extracted ones.
        mgr.set_auto_labels(
            &root.join("lonely_recipe.txt"),
            vec!["cooking".into(), "breakfast".into()],
            Some("Simple banana pancake recipe.".into()),
            true,
        )
        .unwrap();
        let map2 = mgr.knowledge_map(&KnowledgeMapOptions::default()).unwrap();
        let recipe = map2.nodes.iter().find(|n| n.label == "lonely_recipe").unwrap();
        assert!(recipe.ai_refined);
        assert_eq!(recipe.auto_labels, vec!["cooking", "breakfast"]);
        assert_eq!(recipe.summary.as_deref(), Some("Simple banana pancake recipe."));
    }
}
