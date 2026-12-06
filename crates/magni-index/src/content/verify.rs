use anyhow::{Context, Result};
use magni_core::{ContextHunk, ContextLine, Query};
use regex::{Regex, RegexBuilder};

/// Compiled exact & regex matchers for fast single-pass candidate verification + context extraction.
pub struct CompiledMatcher {
    /// Positive matchers — ALL must appear in a matching file (AND semantics).
    positives: Vec<Regex>,
    /// Negative matchers — NONE may appear in a matching file (`-term`).
    negatives: Vec<Regex>,
    before_context: usize,
    after_context: usize,
    max_matches_per_file: usize,
}

#[derive(Debug, Clone)]
pub struct FileVerification {
    pub match_count: usize,
    pub hunks: Vec<ContextHunk>,
}

impl CompiledMatcher {
    pub fn compile(query: &Query) -> Result<Self> {
        let mut positives = Vec::new();
        for term in &query.terms {
            let escaped = regex::escape(term);
            let re = RegexBuilder::new(&escaped)
                .case_insensitive(!query.case_sensitive)
                .build()
                .with_context(|| format!("compiling literal matcher for `{term}`"))?;
            positives.push(re);
        }
        for pat in &query.regex_patterns {
            let re = RegexBuilder::new(pat)
                .case_insensitive(!query.case_sensitive)
                .build()
                .with_context(|| format!("invalid regex pattern `{pat}`"))?;
            positives.push(re);
        }

        let mut negatives = Vec::new();
        for neg in &query.exclude_terms {
            let escaped = regex::escape(neg);
            let re = RegexBuilder::new(&escaped)
                .case_insensitive(!query.case_sensitive)
                .build()
                .with_context(|| format!("compiling exclude matcher for `{neg}`"))?;
            negatives.push(re);
        }

        Ok(Self {
            positives,
            negatives,
            before_context: query.before_context,
            after_context: query.after_context,
            max_matches_per_file: query.max_matches_per_file.max(1),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.positives.is_empty()
    }

    /// Verify a candidate file's text and extract surrounding `-B/-A` context hunks with highlight spans.
    pub fn verify_text(&self, text: &str) -> Option<FileVerification> {
        // 1. Fast whole-file rejection: every positive must appear, no negative may appear.
        for neg in &self.negatives {
            if neg.is_match(text) {
                return None;
            }
        }
        for pos in &self.positives {
            if !pos.is_match(text) {
                return None;
            }
        }

        if self.positives.is_empty() {
            return Some(FileVerification {
                match_count: 0,
                hunks: Vec::new(),
            });
        }

        // 2. Scan lines to record matching lines & highlight spans.
        let lines: Vec<&str> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();

        let mut matched_lines: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        let mut total_matches = 0usize;

        for (idx, line) in lines.iter().enumerate() {
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for re in &self.positives {
                for m in re.find_iter(line) {
                    ranges.push((m.start(), m.end()));
                }
            }
            if !ranges.is_empty() {
                total_matches += 1;
                if matched_lines.len() < self.max_matches_per_file {
                    ranges.sort_unstable();
                    let merged = merge_ranges(ranges);
                    matched_lines.push((idx, merged));
                }
            }
        }

        if matched_lines.is_empty() {
            // Could happen if a multiline regex matched across `\n` — fall back to line of first match.
            if let Some(m) = self.positives[0].find(text) {
                let line_idx = text[..m.start()].bytes().filter(|&b| b == b'\n').count();
                total_matches = 1;
                matched_lines.push((line_idx, Vec::new()));
            } else {
                return None;
            }
        }

        // 3. Merge overlapping/adjacent `[line - before ..= line + after]` windows into ContextHunks.
        let last_line = lines.len().saturating_sub(1);
        let mut windows: Vec<(usize, usize)> = Vec::with_capacity(matched_lines.len());
        for &(idx, _) in &matched_lines {
            let start = idx.saturating_sub(self.before_context);
            let end = (idx + self.after_context).min(last_line);
            if let Some(prev) = windows.last_mut() {
                if start <= prev.1 + 1 {
                    prev.1 = prev.1.max(end);
                    continue;
                }
            }
            windows.push((start, end));
        }

        let match_lookup: std::collections::HashMap<usize, &[(usize, usize)]> = matched_lines
            .iter()
            .map(|(idx, r)| (*idx, r.as_slice()))
            .collect();

        let mut hunks = Vec::with_capacity(windows.len());
        for (start, end) in windows {
            let mut hunk_lines = Vec::with_capacity(end - start + 1);
            for line_idx in start..=end {
                let raw_line = lines[line_idx];
                // Cap individual extremely long lines (e.g. minified JS) cleanly on UTF-8 boundary.
                let (display_text, truncated) = truncate_line(raw_line, 400);
                let (is_match, match_ranges) = match match_lookup.get(&line_idx) {
                    Some(&spans) => {
                        let clipped = if truncated {
                            spans
                                .iter()
                                .filter_map(|&(s, e)| {
                                    if s >= display_text.len() {
                                        None
                                    } else {
                                        Some((s, e.min(display_text.len())))
                                    }
                                })
                                .collect()
                        } else {
                            spans.to_vec()
                        };
                        (true, clipped)
                    }
                    None => (false, Vec::new()),
                };

                hunk_lines.push(ContextLine {
                    line_number: (line_idx + 1) as u64,
                    text: display_text,
                    is_match,
                    match_ranges,
                });
            }
            hunks.push(ContextHunk { lines: hunk_lines });
        }

        Some(FileVerification {
            match_count: total_matches,
            hunks,
        })
    }
}

fn merge_ranges(ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = out.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

fn truncate_line(line: &str, max_bytes: usize) -> (String, bool) {
    if line.len() <= max_bytes {
        return (line.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}...", &line[..end]), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::QueryMode;

    #[test]
    fn extracts_context_hunks_and_highlights() {
        let doc = "\
line 1 intro
line 2 setup
fn parse_query(input: &str) {
    let tokens = tokenize(input);
    tokens
}
line 7 middle
line 8 middle
line 9 middle
fn parse_size(s: &str) -> Option<u64> {
    None
}";
        let mut q = Query::parse_with_mode(r"re:fn\s+parse_\w+", QueryMode::Regex);
        q.before_context = 1;
        q.after_context = 1;
        let matcher = CompiledMatcher::compile(&q).unwrap();

        let res = matcher.verify_text(doc).unwrap();
        assert_eq!(res.match_count, 2);
        assert_eq!(res.hunks.len(), 2);

        // First hunk: lines 2..=4, line 3 matched
        assert_eq!(res.hunks[0].lines[0].line_number, 2);
        assert!(!res.hunks[0].lines[0].is_match);
        assert_eq!(res.hunks[0].lines[1].line_number, 3);
        assert!(res.hunks[0].lines[1].is_match);
        assert_eq!(res.hunks[0].lines[1].match_ranges, vec![(0, 14)]);
        assert_eq!(res.hunks[0].lines[2].line_number, 4);

        // Second hunk: lines 9..=11, line 10 matched
        assert_eq!(res.hunks[1].lines[1].line_number, 10);
        assert!(res.hunks[1].lines[1].is_match);
    }

    #[test]
    fn enforces_negation_and_multi_term_and() {
        let doc = "auth refresh_token logic\nno secrets here\n";
        let q1 = Query::parse_with_mode("refresh_token auth", QueryMode::Content);
        assert!(CompiledMatcher::compile(&q1).unwrap().verify_text(doc).is_some());

        let q2 = Query::parse_with_mode("refresh_token -secrets", QueryMode::Content);
        assert!(CompiledMatcher::compile(&q2).unwrap().verify_text(doc).is_none());
    }
}
