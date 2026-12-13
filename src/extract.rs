use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use zip::ZipArchive;

const MAX_XML_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

pub fn extract_document_text(path: &Path, ext: &str, max_chars: usize) -> String {
    let clean_ext = ext.trim().trim_start_matches('.').to_lowercase();
    match clean_ext.as_str() {
        "pdf" => extract_pdf_text(path, max_chars),
        "docx" => extract_docx_text(path, max_chars),
        "xlsx" => extract_xlsx_text(path, max_chars),
        "pptx" => extract_pptx_text(path, max_chars),
        _ => String::new(),
    }
}

fn extract_pdf_text(path: &Path, max_chars: usize) -> String {
    if let Ok(doc) = lopdf::Document::load(path) {
        let pages = doc.get_pages();
        let mut page_nums: Vec<u32> = pages.keys().copied().collect();
        page_nums.sort();
        let mut out_pages = Vec::new();
        let mut used = 0usize;
        for pnum in page_nums {
            if let Ok(txt) = doc.extract_text(&[pnum]) {
                let clean = txt.trim();
                if clean.is_empty() {
                    continue;
                }
                let block = format!("--- Page {} ---\n{}", pnum, clean);
                used += block.len();
                out_pages.push(block);
                if used >= max_chars {
                    break;
                }
            }
        }
        let joined = out_pages.join("\n\n");
        if !joined.trim().is_empty() {
            return joined.chars().take(max_chars).collect();
        }
    }

    static BT_RE: OnceLock<Regex> = OnceLock::new();
    static STR_RE: OnceLock<Regex> = OnceLock::new();

    let Ok(f) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if f.take(MAX_XML_ENTRY_BYTES).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let raw = String::from_utf8_lossy(&bytes);
    let bt_re = BT_RE.get_or_init(|| Regex::new(r"(?s)BT\s(.*?)\sET").unwrap());
    let str_re = STR_RE.get_or_init(|| Regex::new(r"\(([^()\\]*(?:\\.[^()\\]*)*)\)").unwrap());
    let mut parts = Vec::new();
    for blk in bt_re.captures_iter(&raw) {
        for lit in str_re.captures_iter(&blk[1]) {
            let unesc = lit[1]
                .replace(r"\(", "(")
                .replace(r"\)", ")")
                .replace(r"\n", "\n")
                .replace(r"\\", "\\");
            let t = unesc.trim();
            if !t.is_empty() {
                parts.push(t.to_string());
            }
        }
    }
    parts.join(" ").chars().take(max_chars).collect()
}

fn read_zip_string(archive: &mut ZipArchive<std::fs::File>, name: &str) -> Option<String> {
    let file = archive.by_name(name).ok()?;
    let mut s = String::new();
    file.take(MAX_XML_ENTRY_BYTES).read_to_string(&mut s).ok()?;
    Some(s)
}

fn local_name(bytes: &[u8]) -> &[u8] {
    match bytes.iter().rposition(|&b| b == b':' || b == b'}') {
        Some(idx) => &bytes[idx + 1..],
        None => bytes,
    }
}

fn collect_numbered_zip_entries(
    zip: &mut ZipArchive<std::fs::File>,
    prefix: &str,
    suffix: &str,
) -> Vec<String> {
    let mut entries: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|n| n.starts_with(prefix) && n.ends_with(suffix))
        .collect();
    entries.sort_by_key(|name| {
        let num = name
            .strip_prefix(prefix)
            .and_then(|s| s.strip_suffix(suffix))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        (num, name.clone())
    });
    entries
}

fn extract_docx_text(path: &Path, max_chars: usize) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(mut zip) = ZipArchive::new(file) else {
        return String::new();
    };
    let Some(xml) = read_zip_string(&mut zip, "word/document.xml") else {
        return String::new();
    };
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut paras = Vec::new();
    let mut cur_para = String::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"p" => {
                    in_p = true;
                    cur_para.clear();
                }
                b"t" if in_p => in_t = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"p" => {
                    if !cur_para.trim().is_empty() {
                        paras.push(cur_para.clone());
                    }
                    in_p = false;
                }
                b"t" => in_t = false,
                _ => {}
            },
            Ok(Event::Text(t)) if in_p && in_t => {
                if let Ok(txt) = t.unescape() {
                    cur_para.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    paras.join("\n").chars().take(max_chars).collect()
}

fn parse_shared_strings(sxml: &str) -> Vec<String> {
    let mut shared = Vec::new();
    let mut r = Reader::from_str(sxml);
    let mut buf = Vec::new();
    let mut cur = String::new();
    let mut in_si = false;
    let mut in_t = false;
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"si" => {
                    in_si = true;
                    cur.clear();
                }
                b"t" if in_si => in_t = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"si" => {
                    shared.push(cur.clone());
                    in_si = false;
                }
                b"t" => in_t = false,
                _ => {}
            },
            Ok(Event::Text(t)) if in_si && in_t => {
                if let Ok(txt) = t.unescape() {
                    cur.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    shared
}

fn parse_worksheet(xml: &str, sheet_num: usize, shared: &[String]) -> String {
    let mut r = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut rows_txt = vec![format!("--- Sheet {} ---", sheet_num)];
    let mut cur_row: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut cell_val = String::new();
    let mut in_v = false;
    let mut in_is = false;
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                b"row" => cur_row.clear(),
                b"c" => {
                    cell_type.clear();
                    cell_val.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"t" {
                            cell_type = String::from_utf8_lossy(&attr.value).to_string();
                        }
                    }
                }
                b"v" => in_v = true,
                b"is" | b"t" if in_is || local_name(e.name().as_ref()) == b"is" => {
                    in_is = true;
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                b"row" => {
                    if cur_row.iter().any(|x| !x.is_empty()) {
                        rows_txt.push(cur_row.join(" | "));
                    }
                }
                b"c" => {
                    let resolved = if cell_type == "s" {
                        if let Ok(idx) = cell_val.trim().parse::<usize>() {
                            shared.get(idx).cloned().unwrap_or_default()
                        } else {
                            cell_val.clone()
                        }
                    } else {
                        cell_val.clone()
                    };
                    cur_row.push(resolved);
                }
                b"v" => in_v = false,
                b"is" => in_is = false,
                _ => {}
            },
            Ok(Event::Text(t)) if in_v || in_is => {
                if let Ok(txt) = t.unescape() {
                    cell_val.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    rows_txt.join("\n")
}

fn extract_xlsx_text(path: &Path, max_chars: usize) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(mut zip) = ZipArchive::new(file) else {
        return String::new();
    };
    let shared = read_zip_string(&mut zip, "xl/sharedStrings.xml")
        .map(|sxml| parse_shared_strings(&sxml))
        .unwrap_or_default();

    let sheets = collect_numbered_zip_entries(&mut zip, "xl/worksheets/sheet", ".xml");
    let mut out_blocks = Vec::new();
    let mut used = 0usize;
    for (sidx, sf) in sheets.iter().enumerate() {
        let Some(xml) = read_zip_string(&mut zip, sf) else {
            continue;
        };
        let block = parse_worksheet(&xml, sidx + 1, &shared);
        used += block.chars().count();
        out_blocks.push(block);
        if used >= max_chars {
            break;
        }
    }
    out_blocks.join("\n\n").chars().take(max_chars).collect()
}

fn extract_pptx_text(path: &Path, max_chars: usize) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(mut zip) = ZipArchive::new(file) else {
        return String::new();
    };
    let slides = collect_numbered_zip_entries(&mut zip, "ppt/slides/slide", ".xml");

    let mut out_blocks = Vec::new();
    let mut used = 0usize;
    for (idx, sf) in slides.iter().enumerate() {
        let Some(xml) = read_zip_string(&mut zip, sf) else {
            continue;
        };
        let mut r = Reader::from_str(&xml);
        let mut buf = Vec::new();
        let mut texts = Vec::new();
        let mut in_t = false;
        let mut cur = String::new();
        loop {
            match r.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if local_name(e.name().as_ref()) == b"t" => {
                    in_t = true;
                    cur.clear();
                }
                Ok(Event::End(e)) if local_name(e.name().as_ref()) == b"t" => {
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                    in_t = false;
                }
                Ok(Event::Text(t)) if in_t => {
                    if let Ok(txt) = t.unescape() {
                        cur.push_str(&txt);
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        if !texts.is_empty() {
            let block = format!("--- Slide {} ---\n{}", idx + 1, texts.join("\n"));
            used += block.chars().count();
            out_blocks.push(block);
            if used >= max_chars {
                break;
            }
        }
    }
    out_blocks.join("\n\n").chars().take(max_chars).collect()
}
