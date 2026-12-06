use anyhow::{Result, anyhow};
use lopdf::Document;
use std::path::Path;
use std::time::{Duration, Instant};

/// Panic-isolated, timeout-guarded PDF text extraction emitting `[Page N]` anchors.
pub fn extract_pdf(path: &Path, max_text_bytes: usize, timeout: Duration) -> Result<String> {
    let path_owned = path.to_path_buf();
    let res = std::panic::catch_unwind(move || {
        extract_pdf_inner(&path_owned, max_text_bytes, timeout)
    });
    match res {
        Ok(inner) => inner,
        Err(_) => Err(anyhow!("PDF parser panicked on {}", path.display())),
    }
}

fn extract_pdf_inner(path: &Path, max_text_bytes: usize, timeout: Duration) -> Result<String> {
    let start = Instant::now();
    let doc = Document::load(path)?;
    if doc.is_encrypted() {
        return Ok(String::new());
    }

    let pages = doc.get_pages(); // BTreeMap<u32, ObjectId>, already sorted 1..=N
    let mut out = String::with_capacity(8192);

    for &page_num in pages.keys() {
        if out.len() >= max_text_bytes || start.elapsed() >= timeout {
            break;
        }
        let Ok(raw_page_text) = doc.extract_text(&[page_num]) else {
            continue;
        };
        let cleaned = normalize_pdf_page_text(&raw_page_text);
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        push_capped(&mut out, &format!("[Page {page_num}]\n"), max_text_bytes);
        push_capped(&mut out, &cleaned, max_text_bytes);
        push_capped(&mut out, "\n", max_text_bytes);
    }

    Ok(out)
}

fn normalize_pdf_page_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

fn push_capped(out: &mut String, s: &str, max_bytes: usize) {
    let rem = max_bytes.saturating_sub(out.len());
    if rem == 0 {
        return;
    }
    if s.len() <= rem {
        out.push_str(s);
    } else {
        let mut end = rem;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};
    use lopdf::{Object, Stream, dictionary};

    #[test]
    fn extracts_synthetic_pdf_with_page_anchors() {
        let dir = std::env::temp_dir().join(format!("mymagni-pdf-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pdf_path = dir.join("invoice_2026.pdf");

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 700.into()]),
                Operation::new(
                    "Tj",
                    vec![Object::string_literal("MyMagni Invoice 2026 Total 9500 USD")],
                ),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(&pdf_path).unwrap();

        let text = extract_pdf(&pdf_path, 1024 * 1024, Duration::from_secs(5)).unwrap();
        assert!(text.contains("[Page 1]"));
        assert!(text.contains("MyMagni Invoice 2026 Total 9500 USD"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
