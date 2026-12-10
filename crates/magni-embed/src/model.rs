//! Pinned embedding model and its verified download.
//!
//! Files come from a fixed Hugging Face revision and are checked against SHA-256 digests compiled
//! into the binary, so a changed or tampered upstream file is rejected rather than loaded.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct ModelFile {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

#[derive(Debug)]
pub struct ModelSpec {
    /// Stable id stored with every vector; changing models invalidates stored vectors.
    pub id: &'static str,
    pub dim: usize,
    pub max_tokens: usize,
    pub query_prefix: &'static str,
    pub passage_prefix: &'static str,
    pub onnx_file: &'static str,
    pub tokenizer_file: &'static str,
    pub files: &'static [ModelFile],
    pub license: &'static str,
    pub source: &'static str,
}

/// intfloat/multilingual-e5-small (MIT), INT8-quantized ONNX export by Xenova.
pub static E5_SMALL: ModelSpec = ModelSpec {
    id: "multilingual-e5-small-int8",
    dim: 384,
    max_tokens: 512,
    query_prefix: "query: ",
    passage_prefix: "passage: ",
    onnx_file: "model_quantized.onnx",
    tokenizer_file: "tokenizer.json",
    files: &[
        ModelFile {
            name: "model_quantized.onnx",
            url: "https://huggingface.co/Xenova/multilingual-e5-small/resolve/761b726dd34fb83930e26aab4e9ac3899aa1fa78/onnx/model_quantized.onnx",
            sha256: "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193",
            size: 118_308_185,
        },
        ModelFile {
            name: "tokenizer.json",
            url: "https://huggingface.co/Xenova/multilingual-e5-small/resolve/761b726dd34fb83930e26aab4e9ac3899aa1fa78/tokenizer.json",
            sha256: "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
            size: 17_082_730,
        },
    ],
    license: "MIT",
    source: "https://huggingface.co/intfloat/multilingual-e5-small",
};

/// ONNX Runtime CPU build, taken from Microsoft's official `onnxruntime` Python wheel (the smallest
/// official CPU-only package that contains `onnxruntime.dll`). Only the DLL and its license files
/// are extracted.
#[derive(Debug)]
pub struct RuntimeSpec {
    pub version: &'static str,
    pub archive: ModelFile,
    /// (path inside the archive, file name on disk)
    pub members: &'static [(&'static str, &'static str)],
    pub dll_name: &'static str,
}

pub static ORT_RUNTIME: RuntimeSpec = RuntimeSpec {
    version: "1.32.0",
    archive: ModelFile {
        name: "onnxruntime-1.32.0-cp313-cp313-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/6f/ee/a776ccc71ba54de3739c20c7c815d9695c55db1d08e2b3c621452676c23f/onnxruntime-1.32.0-cp313-cp313-win_amd64.whl",
        sha256: "c7f9aa98036ba2a47aa041a4a8c6d0a1f7bfe1bde44c131dcd15ce334f2f148d",
        size: 16_697_937,
    },
    members: &[
        ("onnxruntime/capi/onnxruntime.dll", "onnxruntime.dll"),
        ("onnxruntime/LICENSE", "LICENSE.txt"),
        ("onnxruntime/ThirdPartyNotices.txt", "ThirdPartyNotices.txt"),
    ],
    dll_name: "onnxruntime.dll",
};

/// `<models_root>/onnxruntime-<version>`.
pub fn runtime_dir(models_root: &Path) -> PathBuf {
    models_root.join(format!("onnxruntime-{}", ORT_RUNTIME.version))
}

/// Where to load ONNX Runtime from, in order: `ORT_DYLIB_PATH`, next to the executable (an
/// installer may ship it), then the downloaded copy under `models_root`.
pub fn find_runtime(models_root: &Path) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ORT_DYLIB_PATH").map(PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(ORT_RUNTIME.dll_name)))
    {
        if p.is_file() {
            return Some(p);
        }
    }
    let p = runtime_dir(models_root).join(ORT_RUNTIME.dll_name);
    p.is_file().then_some(p)
}

/// Download (verified) and unpack ONNX Runtime unless one is already available.
pub fn ensure_runtime(models_root: &Path, mut progress: impl FnMut(u64, u64)) -> Result<PathBuf> {
    if let Some(p) = find_runtime(models_root) {
        return Ok(p);
    }
    let dir = runtime_dir(models_root);
    std::fs::create_dir_all(&dir)?;
    let archive = dir.join(ORT_RUNTIME.archive.name);
    download_verified(&ORT_RUNTIME.archive, &archive, 0, ORT_RUNTIME.archive.size, &mut progress)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive)?)?;
    for (member, out_name) in ORT_RUNTIME.members {
        let mut entry = zip
            .by_name(member)
            .with_context(|| format!("{member} missing from {}", ORT_RUNTIME.archive.name))?;
        let tmp = dir.join(format!("{out_name}.part"));
        let mut out = std::fs::File::create(&tmp)?;
        std::io::copy(&mut entry, &mut out)?;
        out.flush()?;
        drop(out);
        std::fs::rename(&tmp, dir.join(out_name))?;
    }
    drop(zip);
    let _ = std::fs::remove_file(&archive);
    Ok(dir.join(ORT_RUNTIME.dll_name))
}

/// Total bytes [`ensure_model`] + [`ensure_runtime`] would download right now.
pub fn pending_download_bytes(models_root: &Path, spec: &ModelSpec) -> u64 {
    let dir = model_dir(models_root, spec);
    let model: u64 = spec
        .files
        .iter()
        .filter(|f| std::fs::metadata(dir.join(f.name)).map(|m| m.len() != f.size).unwrap_or(true))
        .map(|f| f.size)
        .sum();
    let rt = if find_runtime(models_root).is_some() { 0 } else { ORT_RUNTIME.archive.size };
    model + rt
}

/// `<models_root>/<spec.id>`.
pub fn model_dir(models_root: &Path, spec: &ModelSpec) -> PathBuf {
    models_root.join(spec.id)
}

/// All files present with the expected sizes (hashes are verified at download time).
pub fn model_present(models_root: &Path, spec: &ModelSpec) -> bool {
    let dir = model_dir(models_root, spec);
    spec.files.iter().all(|f| {
        std::fs::metadata(dir.join(f.name))
            .map(|m| m.len() == f.size)
            .unwrap_or(false)
    })
}

/// Download any missing file, verifying SHA-256 before it is moved into place.
/// `progress(done_bytes, total_bytes)` is called as bytes arrive.
pub fn ensure_model(
    models_root: &Path,
    spec: &ModelSpec,
    mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let dir = model_dir(models_root, spec);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let total: u64 = spec.files.iter().map(|f| f.size).sum();
    let mut done = 0u64;
    for f in spec.files {
        let dest = dir.join(f.name);
        if std::fs::metadata(&dest).map(|m| m.len() == f.size).unwrap_or(false) {
            done += f.size;
            progress(done, total);
            continue;
        }
        download_verified(f, &dest, done, total, &mut progress)?;
        done += f.size;
    }
    Ok(dir)
}

/// Stream `f.url` to `dest` via a `.part` file, accepting it only if size and SHA-256 match.
fn download_verified(
    f: &ModelFile,
    dest: &Path,
    base: u64,
    total: u64,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let part = dest.with_extension("part");
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build(),
    );
    let resp = agent
        .get(f.url)
        .call()
        .with_context(|| format!("downloading {}", f.url))?;
    let mut reader = resp.into_body().into_reader();
    let mut out =
        std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        got += n as u64;
        progress(base + got, total);
    }
    out.flush()?;
    drop(out);
    let digest = format!("{:x}", hasher.finalize());
    if got != f.size || digest != f.sha256 {
        let _ = std::fs::remove_file(&part);
        bail!(
            "{} failed verification (got {got} bytes, sha256 {digest}); not installed",
            f.name
        );
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}
