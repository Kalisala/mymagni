pub mod cache;
pub mod ooxml;
pub mod pdf;

pub use cache::{TextCache, TextCacheStats};

use std::path::Path;
use std::time::Duration;

/// Default maximum rich document binary size (50 MiB).
pub const DEFAULT_MAX_RICH_DOC_BYTES: u64 = 50 * 1024 * 1024;
/// Default cap on extracted plain text per rich document (4 MiB).
pub const DEFAULT_MAX_EXTRACTED_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Default per-PDF extraction timeout so corrupt/pathological PDFs never stall workers.
pub const DEFAULT_PDF_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RichDocKind {
    Docx,
    Xlsx,
    Pptx,
    Pdf,
}

impl RichDocKind {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            "pptx" => Some(Self::Pptx),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docx => "DOCX",
            Self::Xlsx => "XLSX",
            Self::Pptx => "PPTX",
            Self::Pdf => "PDF",
        }
    }
}

pub fn is_rich_doc_path(path: &Path) -> bool {
    RichDocKind::from_path(path).is_some()
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub max_file_bytes: u64,
    pub max_text_bytes: usize,
    pub pdf_timeout: Duration,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_RICH_DOC_BYTES,
            max_text_bytes: DEFAULT_MAX_EXTRACTED_TEXT_BYTES,
            pdf_timeout: DEFAULT_PDF_TIMEOUT,
        }
    }
}

/// Extract searchable UTF-8 text (with structural `[Page N]` / `[Sheet: ...]` / `[Slide N]` anchors)
/// from a rich document (PDF, DOCX, XLSX, PPTX). Returns `None` if unsupported, oversized, or unreadable.
pub fn extract_rich_document(path: &Path, opts: &ExtractOptions) -> Option<String> {
    let kind = RichDocKind::from_path(path)?;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > opts.max_file_bytes {
        return None;
    }

    let result = match kind {
        RichDocKind::Docx => ooxml::extract_docx(path, opts.max_text_bytes),
        RichDocKind::Xlsx => ooxml::extract_xlsx(path, opts.max_text_bytes),
        RichDocKind::Pptx => ooxml::extract_pptx(path, opts.max_text_bytes),
        RichDocKind::Pdf => pdf::extract_pdf(path, opts.max_text_bytes, opts.pdf_timeout),
    };

    match result {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), kind = kind.as_str(), error = %err, "rich document extraction skipped");
            None
        }
    }
}
