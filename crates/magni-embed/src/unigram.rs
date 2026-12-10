//! Minimal SentencePiece-Unigram tokenizer for XLM-RoBERTa-family models (e5 multilingual).
//!
//! A faithful re-implementation of exactly the Hugging Face `tokenizers` pipeline declared by the
//! pinned `tokenizer.json`, without the 3.4 MB general-purpose crate:
//!
//! 1. split out special tokens (`<s>`, `</s>`, ...) as written in the raw text;
//! 2. normalize each other segment: SentencePiece `Precompiled` charsmap (NFKC-like, applied per
//!    grapheme as HF does, via the same `spm_precompiled` crate), then collapse runs of spaces;
//! 3. `Metaspace`: spaces → `▁`, prepend `▁`, split before every `▁`;
//! 4. Unigram Viterbi per word (highest total log-probability; unknown characters score
//!    `min_score - 10` and consecutive unknowns fuse into one `<unk>`);
//! 5. `<s> … </s>`, truncated to `max_len`.
//!
//! [`UnigramTokenizer::from_json`] refuses any tokenizer config other than this pipeline, and a
//! test checks token-for-token equality with HF `tokenizers` over a multilingual corpus.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use spm_precompiled::Precompiled;
use std::collections::HashMap;

const UNK_PENALTY: f64 = 10.0;
const META: char = '\u{2581}'; // ▁

pub struct UnigramTokenizer {
    pieces: HashMap<String, (u32, f64)>,
    max_piece_bytes: usize,
    min_score: f64,
    unk_id: u32,
    bos_id: u32,
    eos_id: u32,
    pub pad_id: u32,
    /// Special tokens matched in raw text, longest first.
    specials: Vec<(String, u32)>,
    charsmap: Precompiled,
}

#[derive(Deserialize)]
struct Json {
    added_tokens: Vec<AddedToken>,
    normalizer: Value,
    pre_tokenizer: Value,
    post_processor: Value,
    model: ModelJson,
}

#[derive(Deserialize)]
struct AddedToken {
    id: u32,
    content: String,
    special: bool,
    normalized: bool,
}

#[derive(Deserialize)]
struct ModelJson {
    #[serde(rename = "type")]
    kind: String,
    unk_id: Option<u32>,
    vocab: Vec<(String, f64)>,
    #[serde(default)]
    byte_fallback: bool,
}

impl UnigramTokenizer {
    pub fn from_file(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_json(&bytes)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let j: Json = serde_json::from_slice(bytes).context("parsing tokenizer.json")?;
        if j.model.kind != "Unigram" || j.model.byte_fallback {
            bail!("unsupported tokenizer model {:?}", j.model.kind);
        }
        // normalizer: Sequence[Precompiled, Replace(" {2,}" → " ")]
        let norms = j.normalizer["normalizers"].as_array().context("unsupported normalizer")?;
        if j.normalizer["type"] != "Sequence"
            || norms.len() != 2
            || norms[0]["type"] != "Precompiled"
            || norms[1]["type"] != "Replace"
            || norms[1]["pattern"]["Regex"] != " {2,}"
            || norms[1]["content"] != " "
        {
            bail!("unsupported tokenizer normalizer");
        }
        // Its deserializer borrows the base64 text, so parse from a string rather than a Value.
        let charsmap: Precompiled = serde_json::from_str(&norms[0].to_string())
            .context("reading precompiled charsmap")?;
        // pre_tokenizer: Metaspace("▁", prepend always, split)
        let pt = &j.pre_tokenizer;
        let prepend_ok = pt["add_prefix_space"] == true
            || pt["prepend_scheme"] == "always";
        if pt["type"] != "Metaspace"
            || pt["replacement"] != "\u{2581}"
            || !prepend_ok
            || pt["split"] == false
        {
            bail!("unsupported tokenizer pre-tokenizer");
        }
        // post_processor: <s> $A </s>
        let single = &j.post_processor["single"];
        if j.post_processor["type"] != "TemplateProcessing"
            || single[0]["SpecialToken"]["id"] != "<s>"
            || single[1]["Sequence"]["id"] != "A"
            || single[2]["SpecialToken"]["id"] != "</s>"
            || single.as_array().map(|a| a.len()) != Some(3)
        {
            bail!("unsupported tokenizer post-processor");
        }

        let mut pieces = HashMap::with_capacity(j.model.vocab.len());
        let mut min_score = f64::INFINITY;
        let mut max_piece_bytes = 0;
        for (id, (piece, score)) in j.model.vocab.into_iter().enumerate() {
            min_score = min_score.min(score);
            max_piece_bytes = max_piece_bytes.max(piece.len());
            // Later duplicates win, as in HF's token→id map.
            pieces.insert(piece, (id as u32, score));
        }
        let id_of = |s: &str| -> Result<u32> {
            j.added_tokens
                .iter()
                .find(|t| t.content == s)
                .map(|t| t.id)
                .with_context(|| format!("tokenizer has no {s} token"))
        };
        let mut specials: Vec<(String, u32)> = j
            .added_tokens
            .iter()
            .filter(|t| t.special && !t.normalized)
            .map(|t| (t.content.clone(), t.id))
            .collect();
        specials.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        Ok(Self {
            unk_id: j.model.unk_id.context("tokenizer has no unk_id")?,
            bos_id: id_of("<s>")?,
            eos_id: id_of("</s>")?,
            pad_id: id_of("<pad>")?,
            pieces,
            max_piece_bytes,
            min_score,
            specials,
            charsmap,
        })
    }

    /// Token ids with `<s>`/`</s>`, at most `max_len` long.
    pub fn encode(&self, text: &str, max_len: usize) -> Vec<u32> {
        let budget = max_len.saturating_sub(2);
        let mut ids = Vec::with_capacity(64);
        ids.push(self.bos_id);
        let mut rest = text;
        while !rest.is_empty() && ids.len() <= budget {
            // Leftmost special token; ties → longest (list is sorted longest first).
            let next = self
                .specials
                .iter()
                .filter_map(|(s, id)| rest.find(s.as_str()).map(|p| (p, s.len(), *id)))
                .min_by_key(|&(p, len, _)| (p, std::cmp::Reverse(len)));
            let (plain, special) = match next {
                Some((p, len, id)) => (&rest[..p], Some((len, id))),
                None => (rest, None),
            };
            if !plain.is_empty() {
                self.encode_plain(plain, &mut ids);
            }
            match special {
                Some((len, id)) => {
                    ids.push(id);
                    rest = &rest[plain.len() + len..];
                }
                None => rest = "",
            }
        }
        ids.truncate(budget + 1);
        ids.push(self.eos_id);
        ids
    }

    fn encode_plain(&self, text: &str, out: &mut Vec<u32>) {
        let normalized = self.charsmap.normalize_string(text);
        let mut s = String::with_capacity(normalized.len() + 3);
        let mut prev_space = false;
        for c in normalized.chars() {
            // Replace(" {2,}", " "), then Metaspace(' ' → '▁').
            if c == ' ' {
                if !prev_space {
                    s.push(META);
                }
                prev_space = true;
            } else {
                s.push(c);
                prev_space = false;
            }
        }
        if s.is_empty() {
            return;
        }
        if !s.starts_with(META) {
            s.insert(0, META);
        }
        // Split before every ▁ (MergedWithNext).
        let mut start = 0;
        for (i, c) in s.char_indices() {
            if c == META && i > start {
                self.viterbi(&s[start..i], out);
                start = i;
            }
        }
        self.viterbi(&s[start..], out);
    }

    fn viterbi(&self, word: &str, out: &mut Vec<u32>) {
        #[derive(Clone, Copy)]
        struct Best {
            score: f64,
            start: usize,
            id: u32,
            set: bool,
        }
        let n = word.len();
        let mut best = vec![Best { score: 0.0, start: 0, id: 0, set: false }; n + 1];
        let unk_score = self.min_score - UNK_PENALTY;
        let mut pos = 0;
        while pos < n {
            let here = best[pos].score;
            let mblen = word[pos..].chars().next().map(char::len_utf8).unwrap_or(1);
            let mut has_single = false;
            // Candidate pieces starting here, shortest first (the HF trie's order).
            for (end, _) in word[pos..]
                .char_indices()
                .skip(1)
                .map(|(i, c)| (pos + i, c))
                .chain(std::iter::once((n, ' ')))
                .take_while(|(end, _)| end - pos <= self.max_piece_bytes)
            {
                if let Some(&(id, score)) = self.pieces.get(&word[pos..end]) {
                    let cand = here + score;
                    let t = &mut best[end];
                    if !t.set || cand > t.score {
                        *t = Best { score: cand, start: pos, id, set: true };
                    }
                    if end - pos == mblen {
                        has_single = true;
                    }
                }
            }
            if !has_single {
                let cand = here + unk_score;
                let t = &mut best[pos + mblen];
                if !t.set || cand > t.score {
                    *t = Best { score: cand, start: pos, id: self.unk_id, set: true };
                }
            }
            pos += mblen;
        }
        // Backtrack, fusing consecutive unknowns into one token.
        let mut rev: Vec<u32> = Vec::new();
        let mut end = n;
        let mut unk_end: Option<usize> = None;
        while end > 0 {
            let b = best[end];
            if b.id == self.unk_id {
                unk_end.get_or_insert(end);
            } else {
                if let Some(ue) = unk_end.take() {
                    rev.push(self.fused_unk(&word[end..ue]));
                }
                rev.push(b.id);
            }
            end = b.start;
        }
        if let Some(ue) = unk_end {
            rev.push(self.fused_unk(&word[..ue]));
        }
        out.extend(rev.into_iter().rev());
    }

    /// HF maps a fused unknown span back through the vocabulary.
    fn fused_unk(&self, span: &str) -> u32 {
        self.pieces.get(span).map(|p| p.0).unwrap_or(self.unk_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORPUS: &[&str] = &[
        "query: how do cats sleep?",
        "passage: The cat sleeps on the sofa all afternoon.",
        "貓咪整個下午都在沙發上睡覺。",
        "季度財務報告：營收成長 12%，支出持平。",
        "東京の天気は晴れです。ラーメンを食べました。",
        "서울의 날씨는 맑습니다.",
        "Привет, как дела? Всё хорошо.",
        "مرحبا بالعالم",
        "नमस्ते दुनिया, यह एक परीक्षण है।",
        "Ｆｕｌｌｗｉｄｔｈ ＡＢＣ １２３ and ﬁ ligature, café naïve Ångström",
        "  leading and   multiple    spaces  ",
        "tabs\tand\nnewlines\r\nmixed",
        "emoji 👩‍👩‍👧‍👦 🇹🇼 ❤️ 1️⃣ and symbols ∑∫√ ©®™",
        "special <s> tokens </s> inside <pad> text <unk> and <mask>.",
        "unknown chars: \u{E000}\u{E001} 𓀀𓀁 ꙮ",
        "code: fn main() { println!(\"{}\", x[0]); } // ok",
        "URL https://example.com/a?b=c&d=e#frag email a.b@c.de",
        "# Heading › Sub › Title\n- [ ] task\n- [x] done",
        "",
        " ",
        "a",
        "ÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅÅ",
        "e\u{301}e\u{301} combining accents ǅ ﷺ",
        "[Page 3]\nRevenue\t99000\n[Sheet: Q1]",
    ];

    /// Token-for-token equality with HF `tokenizers` on the real e5 tokenizer
    /// (runs when `MAGNI_MODELS_DIR` holds the downloaded model).
    #[test]
    fn matches_hf_tokenizers() {
        let Ok(root) = std::env::var("MAGNI_MODELS_DIR") else {
            return;
        };
        let path = std::path::Path::new(&root)
            .join(crate::E5_SMALL.id)
            .join(crate::E5_SMALL.tokenizer_file);
        let ours = UnigramTokenizer::from_file(&path).unwrap();
        let hf = tokenizers::Tokenizer::from_file(&path).unwrap();
        let mut long = String::new();
        for s in CORPUS {
            long.push_str(s);
            long.push(' ');
        }
        let long = long.repeat(20);
        let mut checked = 0;
        for text in CORPUS.iter().copied().chain([long.as_str()]) {
            let want: Vec<u32> = hf.encode(text, true).unwrap().get_ids().to_vec();
            let got = ours.encode(text, usize::MAX);
            assert_eq!(got, want, "mismatch for {text:?}");
            // Truncation keeps the first tokens and closes with </s>.
            let t = ours.encode(text, 8);
            assert!(t.len() <= 8 && *t.last().unwrap() == ours.eos_id);
            assert_eq!(&t[..t.len() - 1], &want[..t.len() - 1]);
            checked += 1;
        }
        assert_eq!(checked, CORPUS.len() + 1);
    }

    #[test]
    fn rejects_other_pipelines() {
        let bad = br#"{"added_tokens":[],"normalizer":null,"pre_tokenizer":null,"post_processor":null,
            "model":{"type":"BPE","unk_id":0,"vocab":[]}}"#;
        assert!(UnigramTokenizer::from_json(bad).is_err());
    }
}
