use anyhow::{Context, Result};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use zip::ZipArchive;

/// Extract paragraphs, tables, headers, footers, and footnotes from a `.docx` archive.
pub fn extract_docx(path: &Path, max_text_bytes: usize) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening docx {}", path.display()))?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;

    let mut targets: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().to_string();
            if name == "word/document.xml"
                || (name.starts_with("word/header") && name.ends_with(".xml"))
                || (name.starts_with("word/footer") && name.ends_with(".xml"))
                || name == "word/footnotes.xml"
            {
                targets.push(name);
            }
        }
    }
    // Ensure main document comes first.
    targets.sort_by(|a, b| {
        let a_main = a == "word/document.xml";
        let b_main = b == "word/document.xml";
        b_main.cmp(&a_main).then_with(|| a.cmp(b))
    });

    let mut out = String::with_capacity(8192);
    for name in targets {
        if out.len() >= max_text_bytes {
            break;
        }
        if let Ok(mut entry) = archive.by_name(&name) {
            let mut xml = String::new();
            let _ = entry
                .by_ref()
                .take((max_text_bytes * 4) as u64)
                .read_to_string(&mut xml);
            parse_word_xml(&xml, &mut out, max_text_bytes);
        }
    }

    Ok(out)
}

fn parse_word_xml(xml: &str, out: &mut String, max_bytes: usize) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_text = false;
    let mut need_tab = false;

    loop {
        if out.len() >= max_bytes {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"t" => in_text = true,
                    b"tc" => {
                        if need_tab && !out.ends_with('\n') && !out.is_empty() {
                            out.push('\t');
                        }
                        need_tab = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"tab" => out.push('\t'),
                    b"br" | b"cr" => out.push('\n'),
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.unescape() {
                    push_capped(out, &t, max_bytes);
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"t" => in_text = false,
                    b"tc" => need_tab = true,
                    b"p" | b"tr" => {
                        need_tab = false;
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push('\n');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

/// Extract worksheet names and cell text from an `.xlsx` archive with `[Sheet: <name>]` anchors.
pub fn extract_xlsx(path: &Path, max_text_bytes: usize) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening xlsx {}", path.display()))?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;

    // 1. Parse sheet names from xl/workbook.xml if available.
    let sheet_names = read_zip_string(&mut archive, "xl/workbook.xml", 2 * 1024 * 1024)
        .map(|xml| parse_xlsx_sheet_names(&xml))
        .unwrap_or_default();

    // 2. Parse shared strings table from xl/sharedStrings.xml.
    let shared_strings = read_zip_string(&mut archive, "xl/sharedStrings.xml", 16 * 1024 * 1024)
        .map(|xml| parse_xlsx_shared_strings(&xml))
        .unwrap_or_default();

    // 3. Collect and numerically sort worksheet XML entries.
    let mut sheets: Vec<(usize, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().to_string();
            if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
                let num = extract_trailing_number(&name, "sheet").unwrap_or(i + 1);
                sheets.push((num, name));
            }
        }
    }
    sheets.sort_by_key(|(num, _)| *num);

    let mut out = String::with_capacity(8192);
    for (idx, (_, sheet_path)) in sheets.into_iter().enumerate() {
        if out.len() >= max_text_bytes {
            break;
        }
        let label = sheet_names
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{}", idx + 1));

        if let Some(xml) = read_zip_string(&mut archive, &sheet_path, max_text_bytes * 4) {
            let before_len = out.len();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            push_capped(&mut out, &format!("[Sheet: {label}]\n"), max_text_bytes);
            let after_header = out.len();
            parse_xlsx_sheet(&xml, &shared_strings, &mut out, max_text_bytes);
            // If sheet had no text, strip the empty header.
            if out.len() == after_header {
                out.truncate(before_len);
            }
        }
    }

    Ok(out)
}

fn parse_xlsx_sheet_names(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut names = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) if e.local_name().as_ref() == b"sheet" => {
                for attr in e.attributes().flatten() {
                    if attr.key.local_name().as_ref() == b"name" {
                        if let Ok(val) = attr.unescape_value() {
                            names.push(val.into_owned());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    names
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut strings = Vec::new();
    let mut current = String::new();
    let mut in_si = false;
    let mut in_t = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"si" => {
                    in_si = true;
                    current.clear();
                }
                b"t" if in_si => in_t = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_si && in_t => {
                if let Ok(t) = e.unescape() {
                    current.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"si" => {
                    in_si = false;
                    strings.push(std::mem::take(&mut current));
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    strings
}

fn parse_xlsx_sheet(
    xml: &str,
    shared_strings: &[String],
    out: &mut String,
    max_bytes: usize,
) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut cell_type_shared = false;
    let mut in_val = false;
    let mut in_inline_t = false;
    let mut row_cells: Vec<String> = Vec::new();
    let mut cur_val = String::new();

    loop {
        if out.len() >= max_bytes {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"row" => row_cells.clear(),
                b"c" => {
                    cell_type_shared = false;
                    cur_val.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"t" && attr.value.as_ref() == b"s" {
                            cell_type_shared = true;
                        }
                    }
                }
                b"v" => in_val = true,
                b"t" => in_inline_t = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_val || in_inline_t => {
                if let Ok(t) = e.unescape() {
                    cur_val.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"v" => in_val = false,
                b"t" => in_inline_t = false,
                b"c" => {
                    let resolved = if cell_type_shared {
                        cur_val
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|idx| shared_strings.get(idx))
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        std::mem::take(&mut cur_val)
                    };
                    let trimmed = resolved.trim();
                    if !trimmed.is_empty() {
                        row_cells.push(trimmed.to_string());
                    }
                    cur_val.clear();
                }
                b"row" => {
                    if !row_cells.is_empty() {
                        push_capped(out, &row_cells.join("\t"), max_bytes);
                        push_capped(out, "\n", max_bytes);
                        row_cells.clear();
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

/// Extract slides (numerically ordered) and speaker notes from a `.pptx` archive with `[Slide N]` anchors.
pub fn extract_pptx(path: &Path, max_text_bytes: usize) -> Result<String> {
    let file = File::open(path).with_context(|| format!("opening pptx {}", path.display()))?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;

    let mut slides: Vec<(usize, String)> = Vec::new();
    let mut notes: Vec<(usize, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().to_string();
            if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
                if let Some(num) = extract_trailing_number(&name, "slide") {
                    slides.push((num, name));
                }
            } else if name.starts_with("ppt/notesSlides/notesSlide") && name.ends_with(".xml") {
                if let Some(num) = extract_trailing_number(&name, "notesSlide") {
                    notes.push((num, name));
                }
            }
        }
    }
    slides.sort_by_key(|(n, _)| *n);
    notes.sort_by_key(|(n, _)| *n);

    let mut out = String::with_capacity(8192);
    for (num, slide_path) in slides {
        if out.len() >= max_text_bytes {
            break;
        }
        if let Some(xml) = read_zip_string(&mut archive, &slide_path, max_text_bytes * 4) {
            let mut slide_text = String::new();
            parse_drawingml_text(&xml, &mut slide_text, max_text_bytes - out.len());
            let trimmed = slide_text.trim();
            if !trimmed.is_empty() {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                push_capped(&mut out, &format!("[Slide {num}]\n"), max_text_bytes);
                push_capped(&mut out, trimmed, max_text_bytes);
                push_capped(&mut out, "\n", max_text_bytes);
            }
        }
    }

    for (num, note_path) in notes {
        if out.len() >= max_text_bytes {
            break;
        }
        if let Some(xml) = read_zip_string(&mut archive, &note_path, max_text_bytes * 4) {
            let mut note_text = String::new();
            parse_drawingml_text(&xml, &mut note_text, max_text_bytes - out.len());
            let trimmed = note_text.trim();
            if !trimmed.is_empty() {
                push_capped(&mut out, &format!("[Slide {num} Notes]\n"), max_text_bytes);
                push_capped(&mut out, trimmed, max_text_bytes);
                push_capped(&mut out, "\n", max_text_bytes);
            }
        }
    }

    Ok(out)
}

fn parse_drawingml_text(xml: &str, out: &mut String, max_bytes: usize) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_text = false;

    loop {
        if out.len() >= max_bytes {
            break;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"t" => in_text = true,
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.unescape() {
                    push_capped(out, &t, max_bytes);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_text = false,
                b"p" => {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn read_zip_string<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: usize,
) -> Option<String> {
    let mut entry = archive.by_name(name).ok()?;
    let mut buf = String::new();
    entry
        .by_ref()
        .take(max_bytes as u64)
        .read_to_string(&mut buf)
        .ok()?;
    Some(buf)
}

fn extract_trailing_number(path: &str, prefix: &str) -> Option<usize> {
    let file = path.rsplit('/').next()?;
    let rest = file.strip_prefix(prefix)?;
    let num_str = rest.strip_suffix(".xml")?;
    num_str.parse::<usize>().ok()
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
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        for &(name, body) in entries {
            zw.start_file(name, opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn extracts_docx_xlsx_pptx_with_anchors() {
        let dir = std::env::temp_dir().join(format!(
            "mymagni-ooxml-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // DOCX
        let docx_path = dir.join("spec.docx");
        write_zip(
            &docx_path,
            &[(
                "word/document.xml",
                r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
                    <w:body>
                      <w:p><w:r><w:t>Quarterly Architecture Plan</w:t></w:r></w:p>
                      <w:p><w:r><w:t>Migration target: GPUI</w:t></w:r></w:p>
                    </w:body>
                  </w:document>"#,
            )],
        );
        let docx_text = extract_docx(&docx_path, 1024 * 1024).unwrap();
        assert!(docx_text.contains("Quarterly Architecture Plan"));
        assert!(docx_text.contains("Migration target: GPUI"));

        // XLSX
        let xlsx_path = dir.join("budget.xlsx");
        write_zip(
            &xlsx_path,
            &[
                (
                    "xl/workbook.xml",
                    r#"<workbook><sheets><sheet name="Q4 Forecast" sheetId="1"/></sheets></workbook>"#,
                ),
                (
                    "xl/sharedStrings.xml",
                    r#"<sst><si><t>Hardware Budget</t></si><si><t>Approved</t></si></sst>"#,
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    r#"<worksheet><sheetData>
                         <row r="1">
                           <c r="A1" t="s"><v>0</v></c>
                           <c r="B1"><v>42500</v></c>
                           <c r="C1" t="s"><v>1</v></c>
                         </row>
                       </sheetData></worksheet>"#,
                ),
            ],
        );
        let xlsx_text = extract_xlsx(&xlsx_path, 1024 * 1024).unwrap();
        assert!(xlsx_text.contains("[Sheet: Q4 Forecast]"));
        assert!(xlsx_text.contains("Hardware Budget\t42500\tApproved"));

        // PPTX
        let pptx_path = dir.join("deck.pptx");
        write_zip(
            &pptx_path,
            &[
                (
                    "ppt/slides/slide2.xml",
                    r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
                         <a:p><a:r><a:t>Second Slide Roadmap</a:t></a:r></a:p>
                       </p:sld>"#,
                ),
                (
                    "ppt/slides/slide1.xml",
                    r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
                         <a:p><a:r><a:t>Executive Summary</a:t></a:r></a:p>
                       </p:sld>"#,
                ),
            ],
        );
        let pptx_text = extract_pptx(&pptx_path, 1024 * 1024).unwrap();
        let idx1 = pptx_text.find("[Slide 1]").unwrap();
        let idx2 = pptx_text.find("[Slide 2]").unwrap();
        assert!(idx1 < idx2);
        assert!(pptx_text.contains("Executive Summary"));
        assert!(pptx_text.contains("Second Slide Roadmap"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
