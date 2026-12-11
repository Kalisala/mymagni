//! K6: Ask with Citations.
//!
//! Grounded Q&A over retrieved K4 hybrid chunks (with lexical fallback):
//! 1. Retrieve candidate hits via `QueryMode::Hybrid`.
//! 2. Expand the top-K hits into cited excerpts (`path` + line range + optional Page/Sheet/Slide/heading anchor).
//! 3. Prompt a user-configured BYO API (OpenAI-compatible or Anthropic) or local model (Ollama,
//!    LM Studio, llama.cpp) to answer strictly from those sources with inline `[1]`, `[2]` citations.
//! 4. Extract verified citation indices so CLI and GUI can link every claim back to its source line.

pub mod client;
pub mod config;

pub use client::{HttpLlmClient, LlmClient};
pub use config::{AskConfig, ProviderKind, config_path, mask_secret};

use anyhow::{Result, bail};
use magni_core::{ChunkReadResult, SearchHit};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

/// Max characters included per source excerpt in the LLM prompt so context stays focused.
const MAX_EXCERPT_CHARS: usize = 2400;

/// One retrieved, numbered source chunk passed to the LLM and returned with the answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CitedChunk {
    /// 1-based citation number referenced as `[1]`, `[2]`, … in the answer.
    pub index: usize,
    pub full_path: String,
    pub rel_path: String,
    pub file_name: String,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f32>,
    /// Human-readable citation, e.g. `C:\vault\report.pdf (Page 3, L45-L60)`.
    pub citation: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResult {
    pub question: String,
    pub answer: String,
    pub sources: Vec<CitedChunk>,
    /// 1-based indices from `sources` that were actually cited (`[N]`) in `answer`.
    pub cited_indices: Vec<usize>,
    pub model: String,
    pub elapsed_ms: u64,
}

pub fn format_citation(
    path: &str,
    line_start: u32,
    line_end: u32,
    anchor: Option<&str>,
) -> String {
    let lines = if line_start == 0 {
        None
    } else if line_end > line_start {
        Some(format!("L{line_start}-{line_end}"))
    } else {
        Some(format!("L{line_start}"))
    };
    match (anchor.filter(|a| !a.is_empty()), lines) {
        (Some(a), Some(l)) => format!("{path} ({a}, {l})"),
        (Some(a), None) => format!("{path} ({a})"),
        (None, Some(l)) => format!("{path}:{l}"),
        (None, None) => path.to_string(),
    }
}

/// Expand the top-K search hits into numbered, cited source chunks.
///
/// `read_chunk(path, start_line, max_lines)` is supplied by the caller (either proxying
/// `IpcRequest::ReadChunk` to `magnid` or calling `IndexManager::read_chunk` directly).
/// If `read_chunk` fails for a hit (e.g. offline non-cached file), falls back to the hit's own
/// `context_hunks` so answers still get grounded snippets.
pub fn build_sources<F>(
    hits: &[SearchHit],
    top_k: usize,
    max_chunk_lines: usize,
    mut read_chunk: F,
) -> Vec<CitedChunk>
where
    F: FnMut(&Path, u32, usize) -> Result<ChunkReadResult>,
{
    let top_k = top_k.clamp(1, 20);
    let max_chunk_lines = max_chunk_lines.clamp(5, 200);
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for hit in hits {
        if hit.is_dir {
            continue;
        }
        let key = hit.full_path.replace('\\', "/").to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let focus_line = hit
            .semantic
            .as_ref()
            .map(|m| m.line_start)
            .or_else(|| {
                hit.context_hunks
                    .iter()
                    .flat_map(|h| h.lines.iter())
                    .find(|l| l.is_match)
                    .map(|l| l.line_number as u32)
            })
            .unwrap_or(1);
        // Include a small lead-in when jumping to a mid-section lexical match; keep heading/anchor
        // start intact for semantic passages.
        let start_line = if hit.semantic.is_some() {
            focus_line.max(1)
        } else {
            focus_line.saturating_sub(4).max(1)
        };

        let (line_start, line_end, anchor, excerpt) =
            match read_chunk(Path::new(&hit.full_path), start_line, max_chunk_lines) {
                Ok(c) if !c.text.trim().is_empty() => (
                    c.line_start,
                    c.line_end,
                    c.anchor.or_else(|| hit.semantic.as_ref().and_then(|m| m.anchor.clone())),
                    truncate_chars(&c.text, MAX_EXCERPT_CHARS),
                ),
                _ => {
                    let hunk_text: String = hit
                        .context_hunks
                        .iter()
                        .flat_map(|h| h.lines.iter())
                        .map(|l| l.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if hunk_text.trim().is_empty() {
                        continue;
                    }
                    let ls = hit
                        .context_hunks
                        .first()
                        .and_then(|h| h.lines.first())
                        .map(|l| l.line_number as u32)
                        .unwrap_or(focus_line);
                    let le = hit
                        .context_hunks
                        .last()
                        .and_then(|h| h.lines.last())
                        .map(|l| l.line_number as u32)
                        .unwrap_or(ls);
                    (
                        ls,
                        le,
                        hit.semantic.as_ref().and_then(|m| m.anchor.clone()),
                        truncate_chars(&hunk_text, MAX_EXCERPT_CHARS),
                    )
                }
            };

        let index = out.len() + 1;
        let citation = format_citation(&hit.full_path, line_start, line_end, anchor.as_deref());
        out.push(CitedChunk {
            index,
            full_path: hit.full_path.clone(),
            rel_path: hit.rel_path.clone(),
            file_name: hit.file_name.clone(),
            line_start,
            line_end,
            anchor,
            similarity: hit.semantic.as_ref().map(|m| m.similarity),
            citation,
            excerpt,
        });
        if out.len() >= top_k {
            break;
        }
    }
    out
}

/// Build the grounded system & user prompts for the LLM.
pub fn build_prompt(question: &str, sources: &[CitedChunk]) -> (String, String) {
    let system = "\
You are MyMagni's local knowledge assistant. Answer the user's question using ONLY the numbered \
source excerpts provided below.\n\
Rules:\n\
1. Cite every factual statement inline with bracketed source numbers like [1] or [2][3].\n\
2. Never invent citations, file paths, or facts not present in the excerpts.\n\
3. If the excerpts do not contain enough information to answer, say so clearly and state what is missing.\n\
4. Reply in the same language as the user's question. Be concise and direct."
        .to_string();

    let mut user = String::new();
    user.push_str("Sources:\n\n");
    for s in sources {
        user.push_str(&format!("[{}] {}\n", s.index, s.citation));
        for (i, line) in s.excerpt.lines().enumerate() {
            let ln = if s.line_start > 0 {
                s.line_start + i as u32
            } else {
                (i + 1) as u32
            };
            user.push_str(&format!("  {ln}: {line}\n"));
        }
        user.push('\n');
    }
    user.push_str("Question: ");
    user.push_str(question.trim());
    user.push('\n');
    (system, user)
}

/// Extract valid 1-based source indices cited in `answer` (e.g. `[1]`, `[2, 3]`, `[1][4]`),
/// deduplicated in order of first appearance.
pub fn extract_cited_indices(answer: &str, max_index: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let bytes = answer.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_end) = answer[i + 1..].find(']') {
                let inner = &answer[i + 1..i + 1 + rel_end];
                // Accept `[1]`, `[1, 2]`, `[1,2,3]` (only digits, commas, whitespace).
                if !inner.is_empty()
                    && inner
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b == b',' || b == b' ')
                {
                    for part in inner.split(',') {
                        if let Ok(n) = part.trim().parse::<usize>() {
                            if (1..=max_index).contains(&n) && !found.contains(&n) {
                                found.push(n);
                            }
                        }
                    }
                }
                i += rel_end + 2;
                continue;
            }
        }
        i += 1;
    }
    found
}

/// Run grounded Q&A over `sources` using `client`.
pub fn ask_with_client(
    question: &str,
    sources: Vec<CitedChunk>,
    client: &dyn LlmClient,
) -> Result<AskResult> {
    let question = question.trim();
    if question.is_empty() {
        bail!("question cannot be empty");
    }
    if sources.is_empty() {
        bail!("no relevant indexed passages were found for this question");
    }
    let start = Instant::now();
    let (system, user) = build_prompt(question, &sources);
    let answer = client.complete(&system, &user)?;
    let cited_indices = extract_cited_indices(&answer, sources.len());
    Ok(AskResult {
        question: question.to_string(),
        answer,
        sources,
        cited_indices,
        model: client.model_name().to_string(),
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

/// Optional K7 AI label refinement: asks the configured LLM for 3-5 concise topic labels and a
/// 1-line summary for a document. Returns `(labels, summary)`.
pub fn generate_labels(
    title: &str,
    excerpt: &str,
    client: &dyn LlmClient,
) -> Result<(Vec<String>, Option<String>)> {
    let system = "\
You generate concise knowledge-graph topic tags and a one-sentence summary for a document.\n\
Reply with JSON ONLY, no markdown fences, matching:\n\
{\"tags\": [\"topic1\", \"topic2\", \"topic3\"], \"summary\": \"One concise sentence.\"}\n\
Use the document's primary language (e.g. Traditional Chinese or English). Keep tags short (1-3 words, no # prefix).";
    let trimmed = truncate_chars(excerpt.trim(), 3200);
    let user = format!("Title: {title}\n\nExcerpt:\n{trimmed}");
    let raw = client.complete(system, &user)?;
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let json_slice = match (cleaned.find('{'), cleaned.rfind('}')) {
        (Some(s), Some(e)) if e > s => &cleaned[s..=e],
        _ => cleaned,
    };
    let v: serde_json::Value = serde_json::from_str(json_slice)
        .map_err(|e| anyhow::anyhow!("LLM did not return valid JSON for labels ({e}): {cleaned}"))?;
    let tags: Vec<String> = v["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str())
        .map(|s| s.trim().trim_start_matches('#').to_lowercase())
        .filter(|s| !s.is_empty())
        .take(6)
        .collect();
    let summary = v["summary"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if tags.is_empty() {
        bail!("LLM returned no tags");
    }
    Ok((tags, summary))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((b, _)) => format!("{}…", &s[..b]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{ContextHunk, ContextLine, SemanticMatch, VolumeId};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sample_hit(path: &str, name: &str, line: u32, anchor: Option<&str>, sim: f32) -> SearchHit {
        SearchHit {
            volume_id: VolumeId("test".into()),
            volume_label: "test".into(),
            online: true,
            full_path: path.into(),
            rel_path: name.into(),
            file_name: name.into(),
            size: 100,
            mtime_ms: 0,
            is_dir: false,
            score: 1.0,
            name_highlights: vec![],
            match_count: 1,
            context_hunks: vec![ContextHunk {
                lines: vec![ContextLine {
                    line_number: line as u64,
                    text: "fallback snippet line".into(),
                    is_match: true,
                    match_ranges: vec![],
                }],
            }],
            semantic: Some(SemanticMatch {
                similarity: sim,
                line_start: line,
                line_end: line + 2,
                anchor: anchor.map(String::from),
            }),
        }
    }

    #[test]
    fn extracts_inline_citations_and_ignores_invalid() {
        let ans = "Revenue rose 12% [1] across enterprise [2, 3], see [foo] and [99] and [1].";
        assert_eq!(extract_cited_indices(ans, 4), vec![1, 2, 3]);
    }

    #[test]
    fn builds_sources_deduped_and_with_citations() {
        let hits = vec![
            sample_hit("C:\\vault\\rev.md", "rev.md", 3, Some("Q3 Summary"), 0.88),
            sample_hit("C:\\vault\\rev.md", "rev.md", 10, None, 0.70), // duplicate path skipped
            sample_hit("C:\\vault\\cat.md", "cat.md", 1, Some("貓咪"), 0.81),
        ];
        let sources = build_sources(&hits, 5, 20, |p, start, _| {
            Ok(ChunkReadResult {
                full_path: p.to_string_lossy().into_owned(),
                rel_path: p.file_name().unwrap().to_string_lossy().into_owned(),
                line_start: start,
                line_end: start + 1,
                total_lines: 10,
                anchor: None,
                has_more: true,
                text: "Line one\nLine two".into(),
            })
        });
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].index, 1);
        assert_eq!(sources[0].citation, "C:\\vault\\rev.md (Q3 Summary, L3-4)");
        assert_eq!(sources[1].index, 2);
        assert_eq!(sources[1].citation, "C:\\vault\\cat.md (貓咪, L1-2)");
    }

    #[test]
    fn config_presets_save_load_and_mask() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AskConfig::preset("ollama").unwrap();
        assert!(cfg.is_local_endpoint());
        assert_eq!(cfg.provider, ProviderKind::OpenAiCompatible);
        cfg.api_key = Some("sk-1234567890abcdef".into());
        assert_eq!(mask_secret("sk-1234567890abcdef"), "sk-1…cdef");
        assert!(cfg.api_key_status().contains("sk-1…cdef"));
        assert!(!cfg.api_key_status().contains("567890"));
        cfg.save(tmp.path()).unwrap();
        let loaded = AskConfig::load_file(tmp.path()).unwrap();
        assert_eq!(loaded.model, "qwen2.5:7b");
    }

    /// Spawns a one-shot local HTTP server, asserts request path/headers/body, and replies.
    fn spawn_fake_llm(expected_path: &'static str, response_json: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if expected_total.is_none() {
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..pos]);
                        let cl = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                }
                if let Some(total) = expected_total {
                    if data.len() >= total {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&data).into_owned();
            assert!(req.starts_with(&format!("POST {expected_path} ")), "unexpected req: {req}");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_json.len(),
                response_json
            );
            stream.write_all(reply.as_bytes()).unwrap();
            req
        });
        (format!("http://{}", addr), handle)
    }

    #[test]
    fn http_client_works_against_openai_compatible_and_anthropic_servers() {
        let sources = vec![CitedChunk {
            index: 1,
            full_path: "C:\\vault\\rev.md".into(),
            rel_path: "rev.md".into(),
            file_name: "rev.md".into(),
            line_start: 3,
            line_end: 4,
            anchor: Some("Summary".into()),
            similarity: Some(0.86),
            citation: "C:\\vault\\rev.md (Summary, L3-4)".into(),
            excerpt: "Quarterly revenue grew by 12% thanks to enterprise sales.".into(),
        }];

        // 1. OpenAI-compatible (local Ollama-style: no API key needed)
        let (base, h) = spawn_fake_llm(
            "/v1/chat/completions",
            r#"{"choices":[{"message":{"role":"assistant","content":"Revenue grew 12% due to enterprise sales [1]."}}]}"#,
        );
        let cfg = AskConfig {
            provider: ProviderKind::OpenAiCompatible,
            endpoint: format!("{base}/v1"),
            model: "qwen2.5:7b".into(),
            api_key_env: None,
            api_key: None,
            ..AskConfig::default()
        };
        let res = ask_with_client("What drove revenue?", sources.clone(), &HttpLlmClient::new(cfg)).unwrap();
        let raw_req = h.join().unwrap();
        assert!(raw_req.contains("qwen2.5:7b"));
        assert!(raw_req.contains("[1] C:\\\\vault\\\\rev.md"));
        assert_eq!(res.cited_indices, vec![1]);
        assert!(res.answer.contains("[1]"));

        // 2. Anthropic Messages API
        let (base2, h2) = spawn_fake_llm(
            "/v1/messages",
            r#"{"content":[{"type":"text","text":"Enterprise sales drove 12% growth [1]."}]}"#,
        );
        let cfg2 = AskConfig {
            provider: ProviderKind::Anthropic,
            endpoint: base2,
            model: "claude-sonnet-4-20250514".into(),
            api_key_env: None,
            api_key: Some("test-anthropic-key".into()),
            ..AskConfig::default()
        };
        let res2 = ask_with_client("What drove revenue?", sources, &HttpLlmClient::new(cfg2)).unwrap();
        let raw_req2 = h2.join().unwrap();
        assert!(raw_req2.to_ascii_lowercase().contains("x-api-key: test-anthropic-key"));
        assert!(raw_req2.to_ascii_lowercase().contains("anthropic-version: 2023-06-01"));
        assert_eq!(res2.cited_indices, vec![1]);
    }
}
