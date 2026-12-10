//! K4 text embeddings.
//!
//! * [`Embedder`] — what the index needs: L2-normalized vectors for passages and queries.
//! * [`OnnxEmbedder`] — multilingual-e5-small (INT8 ONNX, 384 dims, ~100 languages) on ONNX
//!   Runtime, CPU only, a fixed small thread count so indexing never saturates the machine.
//! * [`HashEmbedder`] — deterministic bag-of-words stand-in for tests (no model needed).
//! * [`model`] — the pinned model spec and a SHA-256-verified downloader.

pub mod model;
pub mod unigram;

use anyhow::{Context, Result, anyhow, bail};
use std::path::Path;
use std::sync::Mutex;

pub use model::{
    E5_SMALL, ModelFile, ModelSpec, ORT_RUNTIME, ensure_model, ensure_runtime, find_runtime,
    model_dir, model_present, pending_download_bytes, runtime_dir,
};

/// Whether text is a search query or a document passage (e5 embeds them asymmetrically).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Query,
    Passage,
}

pub trait Embedder: Send + Sync {
    /// Identifies the vector space; vectors from different ids are not comparable.
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
    /// One L2-normalized vector per input text.
    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>>;
}

pub fn l2_normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

// ------------------------------------------------------------------------------------------------

pub struct OnnxEmbedder {
    spec: &'static ModelSpec,
    session: Mutex<ort::session::Session>,
    tokenizer: unigram::UnigramTokenizer,
    wants_token_types: bool,
}

impl OnnxEmbedder {
    /// Load from a directory holding the spec's files (see [`ensure_model`]), using the ONNX
    /// Runtime library at `runtime` (see [`find_runtime`]). `threads` bounds intra-op parallelism.
    pub fn load(dir: &Path, runtime: &Path, spec: &'static ModelSpec, threads: usize) -> Result<Self> {
        let model_path = dir.join(spec.onnx_file);
        let env = ort::init_from(runtime)
            .map_err(|e| anyhow!("loading ONNX Runtime from {}: {e}", runtime.display()))?
            .with_name("magni-embed")
            .with_telemetry(false)
            .build()
            .map_err(|e| anyhow!("initializing ONNX Runtime: {e}"))?;
        let session = ort::session::Session::builder(&env)
            .map_err(|e| anyhow!("{e}"))?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3)
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(threads.max(1))
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(&model_path)
            .map_err(|e| anyhow!("loading {}: {e}", model_path.display()))?;
        let wants_token_types = session.inputs().iter().any(|i| i.name() == "token_type_ids");
        let tokenizer = unigram::UnigramTokenizer::from_file(&dir.join(spec.tokenizer_file))?;
        Ok(Self {
            spec,
            session: Mutex::new(session),
            tokenizer,
            wants_token_types,
        })
    }
}

impl Embedder for OnnxEmbedder {
    fn model_id(&self) -> &str {
        self.spec.id
    }

    fn dim(&self) -> usize {
        self.spec.dim
    }

    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let prefix = match kind {
            EmbedKind::Query => self.spec.query_prefix,
            EmbedKind::Passage => self.spec.passage_prefix,
        };
        let enc: Vec<Vec<u32>> = texts
            .iter()
            .map(|t| self.tokenizer.encode(&format!("{prefix}{t}"), self.spec.max_tokens))
            .collect();
        let batch = enc.len();
        let seq = enc.iter().map(Vec::len).max().unwrap_or(0);
        if seq == 0 {
            bail!("tokenizer produced no tokens");
        }
        // Pad every row to the batch maximum.
        let mut ids = Vec::with_capacity(batch * seq);
        let mut mask = Vec::with_capacity(batch * seq);
        for e in &enc {
            ids.extend(e.iter().map(|&x| x as i64));
            ids.extend(std::iter::repeat_n(self.tokenizer.pad_id as i64, seq - e.len()));
            mask.extend(std::iter::repeat_n(1i64, e.len()));
            mask.extend(std::iter::repeat_n(0i64, seq - e.len()));
        }
        let shape = [batch as i64, seq as i64];
        let t_ids = ort::value::Tensor::from_array((shape, ids)).map_err(|e| anyhow!("{e}"))?;
        let t_mask =
            ort::value::Tensor::from_array((shape, mask.clone())).map_err(|e| anyhow!("{e}"))?;
        let mut session = self.session.lock().map_err(|_| anyhow!("embedder poisoned"))?;
        let outputs = if self.wants_token_types {
            let t_types = ort::value::Tensor::from_array((shape, vec![0i64; batch * seq]))
                .map_err(|e| anyhow!("{e}"))?;
            session.run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask,
                "token_type_ids" => t_types,
            ])
        } else {
            session.run(ort::inputs!["input_ids" => t_ids, "attention_mask" => t_mask])
        }
        .map_err(|e| anyhow!("inference: {e}"))?;
        let (out_shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("{e}"))
            .context("reading last_hidden_state")?;
        let hidden = *out_shape.last().ok_or_else(|| anyhow!("bad output shape"))? as usize;
        if hidden != self.spec.dim {
            bail!("model returned {hidden} dims, expected {}", self.spec.dim);
        }
        // Mean pooling over real (non-padding) tokens, then L2 normalization.
        let mut out = Vec::with_capacity(batch);
        for b in 0..batch {
            let mut v = vec![0f32; hidden];
            let mut count = 0f32;
            for t in 0..seq {
                if mask[b * seq + t] == 0 {
                    continue;
                }
                count += 1.0;
                let row = &data[(b * seq + t) * hidden..(b * seq + t + 1) * hidden];
                v.iter_mut().zip(row).for_each(|(a, x)| *a += x);
            }
            if count > 0.0 {
                v.iter_mut().for_each(|a| *a /= count);
            }
            l2_normalize(&mut v);
            out.push(v);
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------------------------------------

/// Deterministic hashed bag-of-words embedder for tests: texts sharing words are similar.
pub struct HashEmbedder {
    pub dim: usize,
}

impl Embedder for HashEmbedder {
    fn model_id(&self) -> &str {
        "test-hash-bow"
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[&str], _kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0f32; self.dim];
                for w in t
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| !w.is_empty())
                {
                    let mut h: u64 = 0xcbf29ce484222325;
                    for b in w.to_lowercase().bytes() {
                        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
                    }
                    v[(h % self.dim as u64) as usize] += 1.0;
                }
                l2_normalize(&mut v);
                v
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn hash_embedder_is_normalized_and_lexical() {
        let e = HashEmbedder { dim: 64 };
        let v = e.embed(&["red apple pie", "apple pie recipe", "tax invoice"], EmbedKind::Passage).unwrap();
        assert!((dot(&v[0], &v[0]) - 1.0).abs() < 1e-5);
        assert!(dot(&v[0], &v[1]) > dot(&v[0], &v[2]));
    }

    /// Runs the real model when `MAGNI_MODELS_DIR` is set (downloads, verified, if missing).
    #[test]
    fn e5_small_multilingual_semantics() {
        let Ok(root) = std::env::var("MAGNI_MODELS_DIR") else {
            return;
        };
        let root = Path::new(&root);
        let rt = ensure_runtime(root, |_, _| {}).unwrap();
        let dir = ensure_model(root, &E5_SMALL, |_, _| {}).unwrap();
        let e = OnnxEmbedder::load(&dir, &rt, &E5_SMALL, 2).unwrap();
        let t = std::time::Instant::now();
        let docs = e
            .embed(
                &[
                    "The quarterly revenue grew by 12 percent thanks to strong sales.",
                    "我們的貓咪喜歡在窗邊曬太陽。",
                    "Le chat dort sur le canapé toute la journée.",
                ],
                EmbedKind::Passage,
            )
            .unwrap();
        let q_cat = &e.embed(&["sleeping cat"], EmbedKind::Query).unwrap()[0];
        let q_money = &e.embed(&["財報 營收成長"], EmbedKind::Query).unwrap()[0];
        println!("3 passages + 2 queries in {:?}", t.elapsed());
        assert_eq!(docs[0].len(), 384);
        let s = |q: &[f32]| docs.iter().map(|d| dot(q, d)).collect::<Vec<_>>();
        let (sc, sm) = (s(q_cat), s(q_money));
        println!("cat: {sc:?}\nmoney: {sm:?}");
        assert!(sc[1] > sc[0] && sc[2] > sc[0], "cat query prefers cat passages (zh + fr)");
        assert!(sm[0] > sm[1] && sm[0] > sm[2], "zh finance query prefers the English revenue passage");

        // Batch padding: DynamicQuantizeLinear scales activations per batch, so pairing a short
        // sequence with a long one drifts slightly (cos > 0.99), whereas identical-length batches
        // match to floating-point precision.
        let solo = &e.embed(&["sleeping cat"], EmbedKind::Query).unwrap()[0];
        let dup = e.embed(&["sleeping cat", "sleeping cat"], EmbedKind::Query).unwrap();
        assert!((dot(solo, &dup[0]) - 1.0).abs() < 1e-5);
        let paired = e
            .embed(
                &[
                    "sleeping cat",
                    "The quarterly revenue grew by 12 percent thanks to strong sales across all regions.",
                ],
                EmbedKind::Query,
            )
            .unwrap();
        let cos = dot(solo, &paired[0]);
        assert!(cos > 0.99, "batch padding drifted too far (cos = {cos})");
    }
}
