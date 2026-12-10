//! Split documents into passages for embedding.
//!
//! Passages never cross a section boundary, so every hit can cite a precise location:
//! - Markdown headings (outside code fences) start a new section; the heading path
//!   (`Note › Heading › Sub`) is prepended to each passage so short passages keep their context.
//! - Extracted rich documents carry `[Page N]`, `[Sheet: X]`, `[Slide N]` and `[Slide N Notes]`
//!   anchor lines (see `magni-extract`); each starts a section whose anchor is the citation.
//!
//! Within a section, lines are packed up to a token budget estimated per script (CJK ≈ 1 token
//! per character, Latin ≈ 4 characters per token), so Chinese and English text produce passages
//! of similar model length. Over-long lines (common in CJK prose and PDFs) are split.

/// Target passage size in estimated model tokens (e5 accepts 512; smaller passages cite better).
pub const TARGET_TOKENS: f32 = 200.0;
/// Documents are cut off after this many passages (a 1000-page PDF still gets its first ~1000).
pub const MAX_CHUNKS_PER_FILE: usize = 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// 1-based, inclusive.
    pub line_start: u32,
    pub line_end: u32,
    /// Citation: `Page 3`, `Sheet: Q1`, `Slide 2` or the nearest Markdown heading.
    pub anchor: Option<String>,
    /// Text given to the embedder (breadcrumb + passage).
    pub text: String,
}

/// Estimated tokens for `s` under a multilingual SentencePiece vocabulary.
pub fn estimate_tokens(s: &str) -> f32 {
    let mut t = 0.0f32;
    for c in s.chars() {
        t += if is_cjk(c) {
            1.0
        } else if c.is_alphanumeric() {
            0.25
        } else if c.is_whitespace() {
            0.0
        } else {
            0.5
        };
    }
    t
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // Hiragana, Katakana
        | 0x3400..=0x4DBF // CJK Ext A
        | 0x4E00..=0x9FFF // CJK Unified
        | 0xAC00..=0xD7AF // Hangul
        | 0xF900..=0xFAFF // CJK Compatibility
        | 0x20000..=0x2FFFF)
}

/// `[Page 3]` → `Page 3`; `[Sheet: Q1]` → `Sheet: Q1`; `[Slide 2 Notes]` → `Slide 2 Notes`.
pub(crate) fn anchor_label(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('[')?.strip_suffix(']')?;
    let ok = inner.strip_prefix("Page ").is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty())
        || inner.strip_prefix("Sheet: ").is_some_and(|n| !n.is_empty())
        || inner.strip_prefix("Slide ").is_some_and(|n| {
            let n = n.strip_suffix(" Notes").unwrap_or(n);
            !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
        });
    ok.then_some(inner)
}

/// `## Title` → (2, "Title").
pub(crate) fn heading(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    if line.len() - t.len() > 3 {
        return None;
    }
    let level = t.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    Some((level, text))
}

pub(crate) fn fence_marker(line: &str) -> Option<&'static str> {
    let t = line.trim_start();
    if t.starts_with("```") {
        Some("```")
    } else if t.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

struct Packer {
    chunks: Vec<Chunk>,
    breadcrumb: String,
    anchor: Option<String>,
    body: String,
    tokens: f32,
    start: u32,
    end: u32,
    has_heading_line: bool,
}

impl Packer {
    fn flush(&mut self) {
        if self.chunks.len() >= MAX_CHUNKS_PER_FILE {
            self.body.clear();
            self.tokens = 0.0;
            return;
        }
        let body = self.body.trim();
        if !body.is_empty() && body.chars().any(|c| c.is_alphanumeric()) {
            let text = if self.breadcrumb.is_empty() || self.has_heading_line {
                body.to_string()
            } else {
                format!("{}\n{}", self.breadcrumb, body)
            };
            self.chunks.push(Chunk {
                line_start: self.start,
                line_end: self.end,
                anchor: self.anchor.clone(),
                text,
            });
        }
        self.body.clear();
        self.tokens = 0.0;
        self.has_heading_line = false;
    }

    fn push_line(&mut self, n: u32, line: &str) {
        let t = estimate_tokens(line);
        if self.tokens > 0.0 && self.tokens + t > TARGET_TOKENS {
            self.flush();
        }
        if t > TARGET_TOKENS {
            // Split an over-long line into budget-sized pieces at char boundaries.
            let mut piece = String::new();
            let mut pt = 0.0;
            for c in line.chars() {
                let ct = estimate_tokens(c.encode_utf8(&mut [0; 4]));
                if pt + ct > TARGET_TOKENS && !piece.is_empty() {
                    self.start_if_empty(n);
                    self.body.push_str(&piece);
                    self.tokens = pt;
                    self.end = n;
                    self.flush();
                    piece.clear();
                    pt = 0.0;
                }
                piece.push(c);
                pt += ct;
            }
            self.start_if_empty(n);
            self.body.push_str(&piece);
            self.body.push('\n');
            self.tokens += pt;
            self.end = n;
            return;
        }
        self.start_if_empty(n);
        self.body.push_str(line);
        self.body.push('\n');
        self.tokens += t;
        self.end = n;
    }

    fn start_if_empty(&mut self, n: u32) {
        if self.body.is_empty() {
            self.start = n;
        }
    }
}

/// Split `text` into passages. `title` (usually the file stem) roots the breadcrumb.
pub fn chunk_text(text: &str, title: &str, markdown: bool) -> Vec<Chunk> {
    let mut p = Packer {
        chunks: Vec::new(),
        breadcrumb: title.to_string(),
        anchor: None,
        body: String::new(),
        tokens: 0.0,
        start: 1,
        end: 1,
        has_heading_line: false,
    };
    let mut headings: Vec<(usize, String)> = Vec::new();
    let mut fence: Option<&'static str> = None;

    for (i, line) in text.lines().enumerate() {
        let n = (i + 1) as u32;
        if markdown {
            if let Some(f) = fence {
                if line.trim_start().starts_with(f) {
                    fence = None;
                }
                p.push_line(n, line);
                continue;
            }
            if let Some(f) = fence_marker(line) {
                fence = Some(f);
                p.push_line(n, line);
                continue;
            }
            if let Some((level, h)) = heading(line) {
                p.flush();
                headings.retain(|(l, _)| *l < level);
                headings.push((level, h.to_string()));
                p.breadcrumb = std::iter::once(title)
                    .chain(headings.iter().map(|(_, h)| h.as_str()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" › ");
                p.anchor = (!h.is_empty()).then(|| h.to_string());
                p.push_line(n, &p.breadcrumb.clone());
                p.has_heading_line = true;
                continue;
            }
        } else if let Some(label) = anchor_label(line) {
            p.flush();
            p.anchor = Some(label.to_string());
            p.breadcrumb = if title.is_empty() {
                label.to_string()
            } else {
                format!("{title} › {label}")
            };
            continue;
        }
        p.push_line(n, line);
    }
    p.flush();
    p.chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_sections_and_breadcrumbs() {
        let md = "# Cats\nCats sleep a lot.\n\n## Food\nThey eat fish.\n```\n# not a heading\n```\n## Play\nYarn.\n";
        let c = chunk_text(md, "pets", true);
        assert_eq!(c.len(), 3, "{c:#?}");
        assert_eq!((c[0].line_start, c[0].line_end), (1, 3));
        assert_eq!(c[0].anchor.as_deref(), Some("Cats"));
        assert!(c[0].text.starts_with("pets › Cats\nCats sleep"));
        assert_eq!(c[1].anchor.as_deref(), Some("Food"));
        assert!(c[1].text.contains("pets › Cats › Food"));
        assert!(c[1].text.contains("# not a heading"), "fenced lines stay in the section");
        assert_eq!((c[2].line_start, c[2].anchor.as_deref()), (9, Some("Play")));
    }

    #[test]
    fn rich_document_anchors_become_citations() {
        let t = "[Page 1]\nIntro text\n[Page 2]\nRevenue grew\n[Sheet: Q1]\nA\t1\n[Slide 3 Notes]\nSpeak slowly\n";
        let c = chunk_text(t, "report", false);
        let anchors: Vec<_> = c.iter().map(|c| c.anchor.clone().unwrap()).collect();
        assert_eq!(anchors, ["Page 1", "Page 2", "Sheet: Q1", "Slide 3 Notes"]);
        assert_eq!(c[1].line_start, 4);
        assert!(c[1].text.starts_with("report › Page 2\nRevenue"));
        // Lookalikes are content, not anchors.
        assert!(anchor_label("[Page two]").is_none());
        assert!(anchor_label("[Slide]").is_none());
    }

    #[test]
    fn budget_is_script_aware_and_long_lines_split() {
        let en = "word ".repeat(1000); // ~1000 tokens on one line
        let c = chunk_text(&en, "", false);
        assert!(c.len() >= 4 && c.len() <= 6, "{}", c.len());
        assert!(c.iter().all(|c| c.line_start == 1 && c.line_end == 1));

        let zh = "貓咪喜歡睡覺。".repeat(100); // 700 CJK chars ≈ 700 tokens
        let c = chunk_text(&zh, "", false);
        assert!(c.len() >= 3, "{}", c.len());
        assert!(c.iter().all(|c| estimate_tokens(&c.text) <= TARGET_TOKENS + 1.0));

        let lines: String = (0..100).map(|i| format!("line number {i} here\n")).collect();
        let c = chunk_text(&lines, "", false);
        for w in c.windows(2) {
            assert_eq!(w[0].line_end + 1, w[1].line_start, "contiguous, no overlap");
        }
    }

    #[test]
    fn empty_and_symbol_only_sections_are_dropped() {
        assert!(chunk_text("", "t", true).is_empty());
        assert!(chunk_text("---\n***\n", "t", false).is_empty());
        let c = chunk_text("# Only heading\n", "t", true);
        assert_eq!(c.len(), 1, "a lone heading still describes the note");
    }
}
