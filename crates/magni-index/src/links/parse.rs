//! Dependency-free Markdown scanner extracting the knowledge-graph facts of a note:
//! links (wiki + Markdown), frontmatter / Logseq properties (`title`, `aliases`, `tags`),
//! inline `#tags`, and headings. Fenced code blocks and inline code spans are skipped.

use magni_core::{LinkKind, NoteLink};
use serde::{Deserialize, Serialize};

const MAX_CONTEXT_CHARS: usize = 240;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    pub line: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedNote {
    pub title: Option<String>,
    pub aliases: Vec<String>,
    /// Tags without the leading `#`, de-duplicated case-insensitively, in first-seen order.
    pub tags: Vec<String>,
    pub headings: Vec<Heading>,
    pub links: Vec<NoteLink>,
}

/// Is this path a Markdown note the link graph should parse?
pub fn is_note_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

pub fn parse_note(text: &str) -> ParsedNote {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut note = ParsedNote::default();
    let lines: Vec<&str> = text.lines().collect();

    let body_start = parse_frontmatter(&lines, &mut note);
    parse_logseq_page_properties(&lines, body_start, &mut note);

    let mut fence: Option<(char, usize)> = None;
    // Frontmatter lines are skipped for links, but Logseq property lines are scanned too
    // (their `[[...]]` values are real links in Logseq).
    for (i, raw_line) in lines.iter().enumerate().skip(body_start) {
        let line_no = (i + 1) as u32;
        let trimmed = raw_line.trim_start();

        if let Some((ch, len)) = fence {
            if is_fence_close(trimmed, ch, len) {
                fence = None;
            }
            continue;
        }
        if let Some(open) = fence_open(trimmed) {
            fence = Some(open);
            continue;
        }

        if let Some(h) = parse_heading(trimmed, line_no) {
            note.headings.push(h);
        }
        scan_inline(raw_line, line_no, &mut note);
    }

    dedupe_ci(&mut note.tags);
    dedupe_ci(&mut note.aliases);
    note
}

// ---------------------------------------------------------------------------------------------
// Frontmatter & Logseq properties
// ---------------------------------------------------------------------------------------------

fn frontmatter_end(lines: &[&str]) -> usize {
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return 0;
    }
    for (i, l) in lines.iter().enumerate().skip(1) {
        let t = l.trim_end();
        if t == "---" || t == "..." {
            return i + 1;
        }
    }
    0
}

/// Parses YAML frontmatter keys we care about; returns the index of the first body line.
fn parse_frontmatter(lines: &[&str], note: &mut ParsedNote) -> usize {
    let end = frontmatter_end(lines);
    if end == 0 {
        return 0;
    }
    let mut current_list: Option<&'static str> = None;
    for l in &lines[1..end - 1] {
        let indented = l.starts_with(' ') || l.starts_with('\t');
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if indented || t.starts_with("- ") || t == "-" {
            if let (Some(key), Some(item)) = (current_list, t.strip_prefix('-')) {
                push_value(note, key, unquote(item.trim()));
            }
            continue;
        }
        current_list = None;
        let Some((key, value)) = t.split_once(':') else {
            continue;
        };
        let Some(key) = canonical_key(key.trim()) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            current_list = Some(key);
            continue;
        }
        for item in split_values(value, key) {
            push_value(note, key, item);
        }
    }
    end
}

/// Logseq page properties: `key:: value` lines at the very top of the page (first block).
fn parse_logseq_page_properties(lines: &[&str], start: usize, note: &mut ParsedNote) {
    let mut i = start;
    while i < lines.len() {
        let t = lines[i].trim().trim_start_matches("- ").trim();
        if t.is_empty() && i == start {
            i += 1;
            continue;
        }
        let Some((key, value)) = t.split_once("::") else {
            break;
        };
        if key.is_empty() || key.contains(char::is_whitespace) {
            break;
        }
        if let Some(k) = canonical_key(key.trim()) {
            for item in split_values(value.trim(), k) {
                push_value(note, k, item);
            }
        }
        i += 1;
    }
}

fn canonical_key(key: &str) -> Option<&'static str> {
    match key.to_ascii_lowercase().as_str() {
        "title" => Some("title"),
        "alias" | "aliases" => Some("aliases"),
        "tag" | "tags" => Some("tags"),
        _ => None,
    }
}

fn split_values(value: &str, key: &str) -> Vec<String> {
    if key == "title" {
        return vec![unquote(value)];
    }
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        // Logseq `[[a]], [[b]]` values must not be mistaken for a YAML flow list.
        .filter(|_| !value.starts_with("[["))
        .unwrap_or(value);
    let mut out = Vec::new();
    for part in inner.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        // Obsidian also accepts space-separated tags: `tags: a b`.
        if key == "tags" && !p.starts_with('"') && !p.starts_with('\'') && !p.starts_with("[[") {
            for t in p.split_whitespace() {
                out.push(unquote(t));
            }
        } else {
            out.push(unquote(p));
        }
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let s = s
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(s);
    let s = s
        .strip_prefix("[[")
        .and_then(|v| v.strip_suffix("]]"))
        .unwrap_or(s);
    s.trim().to_string()
}

fn push_value(note: &mut ParsedNote, key: &str, value: String) {
    if value.is_empty() {
        return;
    }
    match key {
        "title" => note.title = Some(value),
        "aliases" => note.aliases.push(value),
        "tags" => {
            let t = value.trim_start_matches('#').to_string();
            if !t.is_empty() {
                note.tags.push(t);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Block structure
// ---------------------------------------------------------------------------------------------

fn fence_open(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    // A backtick fence's info string may not contain backticks.
    if ch == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_fence_close(trimmed: &str, ch: char, len: usize) -> bool {
    let n = trimmed.chars().take_while(|&c| c == ch).count();
    n >= len && trimmed[n * ch.len_utf8()..].trim().is_empty()
}

fn parse_heading(trimmed: &str, line: u32) -> Option<Heading> {
    // Allow Logseq bullets: `- ## Heading`
    let t = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    let level = t.chars().take_while(|&c| c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &t[level..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(Heading {
        level: level as u8,
        text,
        line,
    })
}

// ---------------------------------------------------------------------------------------------
// Inline scanning
// ---------------------------------------------------------------------------------------------

fn scan_inline(line: &str, line_no: u32, note: &mut ParsedNote) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => {
                // Skip inline code span with a matching backtick run.
                let run = count_run(bytes, i, b'`');
                let close = find_backtick_run(bytes, i + run, run);
                i = match close {
                    Some(end) => end + run,
                    None => i + run,
                };
            }
            b'\\' => i += 2,
            b'!' if bytes.get(i + 1) == Some(&b'[') => {
                if let Some(end) = try_link(line, i + 1, true, line_no, note) {
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'[' => {
                if let Some(end) = try_link(line, i, false, line_no, note) {
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'#' => {
                let prev_ok = i == 0 || {
                    let prev = line[..i].chars().next_back().unwrap_or(' ');
                    prev.is_whitespace() || prev == '(' || prev == ','
                };
                if prev_ok {
                    if let Some((tag, end)) = read_tag(line, i + 1) {
                        note.tags.push(tag);
                        i = end;
                        continue;
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
}

fn count_run(bytes: &[u8], start: usize, ch: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == ch).count()
}

fn find_backtick_run(bytes: &[u8], mut from: usize, run: usize) -> Option<usize> {
    while from < bytes.len() {
        if bytes[from] == b'`' {
            let n = count_run(bytes, from, b'`');
            if n == run {
                return Some(from);
            }
            from += n;
        } else {
            from += 1;
        }
    }
    None
}

fn read_tag(line: &str, start: usize) -> Option<(String, usize)> {
    let mut end = start;
    let mut has_non_digit = false;
    for (off, c) in line[start..].char_indices() {
        if c.is_alphanumeric() || c == '_' || c == '-' || c == '/' {
            if !c.is_ascii_digit() {
                has_non_digit = true;
            }
            end = start + off + c.len_utf8();
        } else {
            break;
        }
    }
    let tag = line[start..end].trim_end_matches('/');
    if tag.is_empty() || !has_non_digit {
        return None;
    }
    Some((tag.to_string(), end))
}

/// Tries to parse a wiki link or Markdown link starting at `open` (`[`). Returns the byte index
/// just after the link on success.
fn try_link(line: &str, open: usize, embed: bool, line_no: u32, note: &mut ParsedNote) -> Option<usize> {
    let bytes = line.as_bytes();
    let start = if embed { open - 1 } else { open };
    if bytes.get(open + 1) == Some(&b'[') {
        // Wiki link `[[...]]`
        let inner_start = open + 2;
        let close = line[inner_start..].find("]]")? + inner_start;
        let inner = &line[inner_start..close];
        if inner.contains("[[") || inner.trim().is_empty() {
            return None;
        }
        let (target_part, alias) = match inner.split_once('|') {
            Some((t, a)) => (t.trim_end_matches('\\'), Some(a.trim().to_string())),
            None => (inner, None),
        };
        let (target, anchor) = split_anchor(target_part);
        note.links.push(NoteLink {
            kind: if embed { LinkKind::WikiEmbed } else { LinkKind::Wiki },
            target,
            anchor,
            alias: alias.filter(|a| !a.is_empty()),
            line: line_no,
            col: char_col(line, start),
            context: context_of(line),
        });
        return Some(close + 2);
    }

    // Markdown link `[text](dest)`; footnotes `[^1]` and task boxes `[ ]` fall out naturally.
    let text_end = find_matching_bracket(bytes, open)?;
    if bytes.get(text_end + 1) != Some(&b'(') {
        return None;
    }
    let dest_start = text_end + 2;
    let (dest, dest_end) = read_destination(line, dest_start)?;
    let text = line[open + 1..text_end].trim().to_string();
    let after = dest_end + 1;

    if dest.is_empty() || is_external(&dest) {
        return Some(after);
    }
    let decoded = percent_decode(&dest);
    let (target, anchor) = split_anchor(&decoded);
    note.links.push(NoteLink {
        kind: if embed {
            LinkKind::MarkdownEmbed
        } else {
            LinkKind::Markdown
        },
        target,
        anchor,
        alias: if text.is_empty() { None } else { Some(text) },
        line: line_no,
        col: char_col(line, start),
        context: context_of(line),
    });
    Some(after)
}

fn find_matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Reads a link destination starting right after `(`. Returns (destination, index of `)`).
fn read_destination(line: &str, start: usize) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    if bytes.get(i) == Some(&b'<') {
        let close = line[i + 1..].find('>')? + i + 1;
        let dest = line[i + 1..close].to_string();
        let paren = line[close + 1..].find(')')? + close + 1;
        return Some((dest, paren));
    }
    let dest_start = i;
    let mut depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            b' ' | b'\t' => break,
            _ => {}
        }
        i += 1;
    }
    let dest = line.get(dest_start..i)?.to_string();
    // Skip optional title, e.g. `(path.md "Title")`.
    let paren = if bytes.get(i) == Some(&b')') {
        i
    } else {
        line[i..].find(')')? + i
    };
    Some((dest, paren))
}

fn is_external(dest: &str) -> bool {
    // URI scheme of 2+ chars (`https:`, `mailto:`, `obsidian:`); `C:/x` is a drive path.
    if let Some(colon) = dest.find(':') {
        let scheme = &dest[..colon];
        if scheme.len() >= 2
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-')
        {
            return true;
        }
        if scheme.len() == 1 {
            return true; // absolute drive path: outside any collection by definition
        }
    }
    dest.starts_with("//") || dest.starts_with("\\\\")
}

fn split_anchor(s: &str) -> (String, Option<String>) {
    match s.split_once('#') {
        Some((t, a)) => {
            let a = a.trim();
            (t.trim().to_string(), if a.is_empty() { None } else { Some(a.to_string()) })
        }
        None => (s.trim().to_string(), None),
    }
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn char_col(line: &str, byte_idx: usize) -> u32 {
    (line[..byte_idx].chars().count() + 1) as u32
}

fn context_of(line: &str) -> String {
    let t = line.trim();
    if t.chars().count() <= MAX_CONTEXT_CHARS {
        return t.to_string();
    }
    let mut s: String = t.chars().take(MAX_CONTEXT_CHARS).collect();
    s.push('…');
    s
}

fn dedupe_ci(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| seen.insert(s.to_lowercase()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wiki_links_with_alias_anchor_and_embed() {
        let n = parse_note("See [[Project Plan#Goals|the plan]] and ![[diagram.png]].\n[[#Local]]");
        assert_eq!(n.links.len(), 3);
        let l = &n.links[0];
        assert_eq!(l.kind, LinkKind::Wiki);
        assert_eq!(l.target, "Project Plan");
        assert_eq!(l.anchor.as_deref(), Some("Goals"));
        assert_eq!(l.alias.as_deref(), Some("the plan"));
        assert_eq!((l.line, l.col), (1, 5));
        assert_eq!(n.links[1].kind, LinkKind::WikiEmbed);
        assert_eq!(n.links[1].target, "diagram.png");
        assert_eq!(n.links[2].target, "");
        assert_eq!(n.links[2].anchor.as_deref(), Some("Local"));
    }

    #[test]
    fn parses_markdown_links_and_skips_external() {
        let n = parse_note(
            "[a](notes/a.md) [b](<My Note.md>) [c](My%20Other.md#Sec \"t\") [w](https://x.io) ![i](img/p.png) [m](mailto:a@b.c)",
        );
        let targets: Vec<_> = n.links.iter().map(|l| (l.kind, l.target.as_str())).collect();
        assert_eq!(
            targets,
            vec![
                (LinkKind::Markdown, "notes/a.md"),
                (LinkKind::Markdown, "My Note.md"),
                (LinkKind::Markdown, "My Other.md"),
                (LinkKind::MarkdownEmbed, "img/p.png"),
            ]
        );
        assert_eq!(n.links[2].anchor.as_deref(), Some("Sec"));
        assert_eq!(n.links[0].alias.as_deref(), Some("a"));
    }

    #[test]
    fn skips_code_fences_and_inline_code() {
        let n = parse_note("```rust\nlet x = [[not]];\n```\n`[[nope]]` [[yes]] #real\n~~~\n#nottag\n~~~");
        assert_eq!(n.links.len(), 1);
        assert_eq!(n.links[0].target, "yes");
        assert_eq!(n.links[0].line, 4);
        assert_eq!(n.tags, vec!["real"]);
    }

    #[test]
    fn parses_yaml_frontmatter_lists() {
        let n = parse_note(
            "---\ntitle: \"Weekly Review\"\naliases:\n  - Review\n  - 週報\ntags: [work, planning]\n---\n# Heading\nBody #Work #inline/nested",
        );
        assert_eq!(n.title.as_deref(), Some("Weekly Review"));
        assert_eq!(n.aliases, vec!["Review", "週報"]);
        assert_eq!(n.tags, vec!["work", "planning", "inline/nested"]);
        assert_eq!(n.headings.len(), 1);
        assert_eq!(n.headings[0].line, 8);
    }

    #[test]
    fn parses_space_separated_frontmatter_tags_and_alias_key() {
        let n = parse_note("---\nalias: Solo\ntags: a b\n---\n");
        assert_eq!(n.aliases, vec!["Solo"]);
        assert_eq!(n.tags, vec!["a", "b"]);
    }

    #[test]
    fn parses_logseq_page_properties() {
        let n = parse_note("alias:: [[LS Alias]], Other\ntags:: [[project]], idea\n\n- body links [[Page]]");
        assert_eq!(n.aliases, vec!["LS Alias", "Other"]);
        assert_eq!(n.tags, vec!["project", "idea"]);
        // property-line [[...]] values are links too, plus the body link
        assert!(n.links.iter().any(|l| l.target == "Page"));
        assert!(n.links.iter().any(|l| l.target == "LS Alias"));
    }

    #[test]
    fn tag_rules() {
        let n = parse_note("#1 #2024 #ok_tag a#notag (#paren) #中文標籤 #a/b/ url/#frag");
        assert_eq!(n.tags, vec!["ok_tag", "paren", "中文標籤", "a/b"]);
    }

    #[test]
    fn heading_is_not_tag_and_cjk_columns_are_char_based() {
        let n = parse_note("## 標題\n中文 [[筆記]]");
        assert!(n.tags.is_empty());
        assert_eq!(n.headings[0].text, "標題");
        assert_eq!(n.links[0].col, 4);
        assert_eq!(n.links[0].target, "筆記");
    }

    #[test]
    fn table_escaped_pipe_alias() {
        let n = parse_note("| [[Note\\|shown]] |");
        assert_eq!(n.links[0].target, "Note");
        assert_eq!(n.links[0].alias.as_deref(), Some("shown"));
    }
}
