use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use quick_xml::events::{BytesText, Event};
use quick_xml::Reader;
use regex::Regex;
use zip::ZipArchive;

const MAX_XML_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ZIP_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_PDF_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PDF_PAGES: usize = 200;
const MAX_DOCX_PARA_DEPTH: usize = 64;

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

fn unescape_pdf_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('(') => out.push('('),
                Some(')') => out.push(')'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn open_regular_nofollow(path: &Path) -> Option<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let f = opts.open(path).ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() {
        return None;
    }
    Some(f)
}

fn clip_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn extract_pdf_text(path: &Path, max_chars: usize) -> String {
    let Some(f) = open_regular_nofollow(path) else {
        return String::new();
    };
    let file_size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if file_size > MAX_PDF_FILE_BYTES {
        return String::new();
    }
    drop(f);
    if let Ok(doc) = lopdf::Document::load_with_options(
        path,
        lopdf::LoadOptions {
            filter: Some(|id, obj| {
                // Skip giant raw binary/image streams that can never yield readable text.
                match obj {
                    lopdf::Object::Stream(ref s)
                        if s.content.len() > MAX_PDF_FILE_BYTES as usize =>
                    {
                        None
                    }
                    _ => Some((id, obj.clone())),
                }
            }),
            strict: false,
            ..Default::default()
        },
    ) {
        let pages = doc.get_pages();
        let mut page_nums: Vec<u32> = pages.keys().copied().collect();
        page_nums.sort();
        page_nums.truncate(MAX_PDF_PAGES);
        let mut out_pages = Vec::new();
        let mut used = 0usize;
        for pnum in page_nums {
            if let Ok(txt) = doc.extract_text(&[pnum]) {
                let clean = txt.trim();
                if clean.is_empty() {
                    continue;
                }
                let block = format!("--- Page {} ---\n{}", pnum, clean);
                used += block.chars().count();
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
    let mut used = 0usize;
    'outer: for blk in bt_re.captures_iter(&raw) {
        for lit in str_re.captures_iter(&blk[1]) {
            let unesc = unescape_pdf_literal(&lit[1]);
            let t = unesc.trim();
            if !t.is_empty() {
                used += t.chars().count() + 1;
                parts.push(t.to_string());
                if used >= max_chars {
                    break 'outer;
                }
            }
        }
    }
    parts.join(" ").chars().take(max_chars).collect()
}

fn read_zip_string(
    archive: &mut ZipArchive<std::fs::File>,
    name: &str,
    remaining_total: &mut u64,
) -> Option<String> {
    if *remaining_total == 0 {
        return None;
    }
    let file = archive.by_name(name).ok()?;
    let cap = (*remaining_total).min(MAX_XML_ENTRY_BYTES);
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf).ok()?;
    *remaining_total = remaining_total.saturating_sub(buf.len() as u64);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

// v5.5.0 (quick-xml 0.42): element names are `QName<'a>` (string-based) and
// `BytesText::unescape` became `xml_content`/`into_inner`; keep the local-name
// helper string-based with the same `:`/`}` split semantics.
fn local_name_str(name: quick_xml::name::QName<'_>) -> std::borrow::Cow<'_, str> {
    let s: &str = name.as_ref();
    match s.rfind([':', '}']) {
        Some(idx) => std::borrow::Cow::Owned(s[idx + 1..].to_string()),
        None => std::borrow::Cow::Owned(s.to_string()),
    }
}

fn text_content<'i>(t: &BytesText<'i>) -> std::borrow::Cow<'i, str> {
    t.xml10_content()
}

fn collect_numbered_zip_entries(
    zip: &ZipArchive<std::fs::File>,
    prefix: &str,
    suffix: &str,
) -> Vec<String> {
    let limit = zip.len().min(MAX_ZIP_ENTRIES);
    let mut entries: Vec<String> = (0..limit)
        .filter_map(|i| zip.name_for_index(i)?.ok().map(|s| s.into_owned()))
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

fn open_capped_zip(path: &Path) -> Option<ZipArchive<std::fs::File>> {
    let file = open_regular_nofollow(path)?;
    let size = file.metadata().ok()?.len();
    if size > MAX_ZIP_FILE_BYTES {
        return None;
    }
    ZipArchive::new(file).ok()
}

fn extract_docx_text(path: &Path, max_chars: usize) -> String {
    let Some(mut zip) = open_capped_zip(path) else {
        return String::new();
    };
    let mut remaining = MAX_ZIP_TOTAL_BYTES;
    let Some(xml) = read_zip_string(&mut zip, "word/document.xml", &mut remaining) else {
        return String::new();
    };
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut paras = Vec::new();
    let mut para_stack: Vec<String> = Vec::new();
    let mut para_overflow: usize = 0;
    let mut total_chars = 0usize;
    let mut t_depth: usize = 0;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name_str(e.name()).as_ref() {
                "p" => {
                    if para_stack.len() < MAX_DOCX_PARA_DEPTH {
                        para_stack.push(String::new());
                    } else {
                        para_overflow += 1;
                    }
                }
                "t" if !para_stack.is_empty() => t_depth += 1,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name_str(e.name()).as_ref() {
                "p" => {
                    if para_overflow > 0 {
                        para_overflow -= 1;
                    } else if let Some(cur_para) = para_stack.pop() {
                        if !cur_para.trim().is_empty() {
                            total_chars = total_chars.saturating_add(cur_para.chars().count() + 1);
                            paras.push(cur_para);
                            if total_chars >= max_chars {
                                break;
                            }
                        }
                    }
                }
                "t" => t_depth = t_depth.saturating_sub(1),
                _ => {}
            },
            Ok(Event::Text(t)) if !para_stack.is_empty() && t_depth > 0 => {
                let txt = text_content(&t);
                if let Some(top) = para_stack.last_mut() {
                    if top.len() < max_chars.saturating_mul(4).max(4096) {
                        top.push_str(&txt);
                    }
                }
            }
            Ok(Event::CData(c)) if !para_stack.is_empty() && t_depth > 0 => {
                if let Some(top) = para_stack.last_mut() {
                    if top.len() < max_chars.saturating_mul(4).max(4096) {
                        top.push_str(c.as_ref());
                    }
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
    const MAX_SHARED_STRINGS: usize = 100_000;
    const MAX_SHARED_ENTRY_BYTES: usize = 64 * 1024;
    const MAX_SHARED_TOTAL_BYTES: usize = 16 * 1024 * 1024;
    let mut shared = Vec::new();
    let mut total_bytes: usize = 0;
    let mut r = Reader::from_str(sxml);
    let mut buf = Vec::new();
    let mut cur = String::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) => {
                if local_name_str(e.name()).as_ref() == "si"
                    && !in_si
                    && shared.len() < MAX_SHARED_STRINGS
                {
                    shared.push(String::new());
                }
            }
            Ok(Event::Start(e)) => match local_name_str(e.name()).as_ref() {
                "si" => {
                    in_si = true;
                    cur.clear();
                }
                "rPh" if in_si => rph_depth += 1,
                "t" if in_si && rph_depth == 0 => in_t = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name_str(e.name()).as_ref() {
                "si" => {
                    if shared.len() >= MAX_SHARED_STRINGS || total_bytes >= MAX_SHARED_TOTAL_BYTES {
                        break;
                    }
                    total_bytes = total_bytes.saturating_add(cur.len());
                    shared.push(cur.clone());
                    in_si = false;
                }
                "rPh" => rph_depth = rph_depth.saturating_sub(1),
                "t" => in_t = false,
                _ => {}
            },
            Ok(Event::Text(t)) if in_si && in_t && rph_depth == 0 => {
                if cur.len() < MAX_SHARED_ENTRY_BYTES {
                    let txt = text_content(&t);
                    let rem = MAX_SHARED_ENTRY_BYTES - cur.len();
                    cur.push_str(clip_utf8_bytes(&txt, rem));
                }
            }
            Ok(Event::CData(c)) if in_si && in_t && rph_depth == 0 => {
                if cur.len() < MAX_SHARED_ENTRY_BYTES {
                    let txt = c.as_ref();
                    let rem = MAX_SHARED_ENTRY_BYTES - cur.len();
                    cur.push_str(clip_utf8_bytes(txt, rem));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    shared
}

fn parse_worksheet(xml: &str, sheet_num: usize, shared: &[String], max_chars: usize) -> String {
    let mut r = Reader::from_str(xml);
    let mut buf = Vec::new();
    let header = format!("--- Sheet {} ---", sheet_num);
    let mut total_chars = header.chars().count();
    let mut rows_txt = vec![header];
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_row_chars = 0usize;
    let mut cell_type = String::new();
    let mut cell_val = String::new();
    let mut in_v = false;
    let mut in_is = false;
    let mut in_t = false;
    let mut rph_depth: usize = 0;
    loop {
        if total_chars >= max_chars {
            break;
        }
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name_str(e.name()).as_ref() {
                "row" => {
                    cur_row.clear();
                    cur_row_chars = 0;
                }
                "c" => {
                    cell_type.clear();
                    cell_val.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == "t" {
                            cell_type = attr.value.into_owned();
                        }
                    }
                }
                "v" => in_v = true,
                "is" => in_is = true,
                "rPh" if in_is => rph_depth += 1,
                "t" if in_is && rph_depth == 0 => in_t = true,
                _ => {}
            },
            Ok(Event::End(e)) => match local_name_str(e.name()).as_ref() {
                "row" => {
                    if cur_row.iter().any(|x| !x.is_empty()) {
                        let line = cur_row.join(" | ");
                        total_chars = total_chars.saturating_add(line.chars().count() + 1);
                        rows_txt.push(line);
                        if total_chars >= max_chars {
                            break;
                        }
                    }
                }
                "c" => {
                    let budget = max_chars.saturating_sub(total_chars + cur_row_chars);
                    if budget == 0 {
                        if cur_row.iter().any(|x| !x.is_empty()) {
                            rows_txt.push(cur_row.join(" | "));
                        }
                        break;
                    }
                    let raw = if cell_type == "s" {
                        if let Ok(idx) = cell_val.trim().parse::<usize>() {
                            shared.get(idx).map(String::as_str).unwrap_or("")
                        } else {
                            cell_val.as_str()
                        }
                    } else {
                        cell_val.as_str()
                    };
                    let resolved: String = raw.chars().take(budget).collect();
                    cur_row_chars = cur_row_chars.saturating_add(resolved.chars().count() + 3);
                    cur_row.push(resolved);
                }
                "v" => in_v = false,
                "is" => {
                    in_is = false;
                    in_t = false;
                }
                "rPh" => rph_depth = rph_depth.saturating_sub(1),
                "t" => in_t = false,
                _ => {}
            },
            Ok(Event::Text(t)) if (in_v || (in_is && in_t)) && rph_depth == 0 => {
                let txt = text_content(&t);
                if cell_val.len() < max_chars.saturating_mul(4).max(4096) {
                    cell_val.push_str(&txt);
                }
            }
            Ok(Event::CData(c)) if (in_v || (in_is && in_t)) && rph_depth == 0 => {
                if cell_val.len() < max_chars.saturating_mul(4).max(4096) {
                    cell_val.push_str(c.as_ref());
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
    let Some(mut zip) = open_capped_zip(path) else {
        return String::new();
    };
    let mut remaining = MAX_ZIP_TOTAL_BYTES;
    let shared = read_zip_string(&mut zip, "xl/sharedStrings.xml", &mut remaining)
        .map(|sxml| parse_shared_strings(&sxml))
        .unwrap_or_default();

    let sheets = collect_numbered_zip_entries(&zip, "xl/worksheets/sheet", ".xml");
    let mut out_blocks = Vec::new();
    let mut used = 0usize;
    for (sidx, sf) in sheets.iter().enumerate() {
        let Some(xml) = read_zip_string(&mut zip, sf, &mut remaining) else {
            continue;
        };
        let block = parse_worksheet(&xml, sidx + 1, &shared, max_chars.saturating_sub(used));
        used += block.chars().count();
        out_blocks.push(block);
        if used >= max_chars {
            break;
        }
    }
    out_blocks.join("\n\n").chars().take(max_chars).collect()
}

fn extract_pptx_text(path: &Path, max_chars: usize) -> String {
    let Some(mut zip) = open_capped_zip(path) else {
        return String::new();
    };
    let slides = collect_numbered_zip_entries(&zip, "ppt/slides/slide", ".xml");

    let mut remaining = MAX_ZIP_TOTAL_BYTES;
    let mut out_blocks = Vec::new();
    let mut used = 0usize;
    for (idx, sf) in slides.iter().enumerate() {
        let Some(xml) = read_zip_string(&mut zip, sf, &mut remaining) else {
            continue;
        };
        let mut r = Reader::from_str(&xml);
        let mut buf = Vec::new();
        let mut texts = Vec::new();
        let mut slide_chars = 0usize;
        let mut in_t = false;
        let mut cur = String::new();
        loop {
            match r.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if local_name_str(e.name()).as_ref() == "t" => {
                    in_t = true;
                    cur.clear();
                }
                Ok(Event::End(e)) if local_name_str(e.name()).as_ref() == "t" => {
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        slide_chars = slide_chars.saturating_add(trimmed.chars().count() + 1);
                        texts.push(trimmed.to_string());
                        if used.saturating_add(slide_chars) >= max_chars {
                            break;
                        }
                    }
                    in_t = false;
                }
                Ok(Event::Text(t)) if in_t => {
                    let txt = text_content(&t);
                    if cur.len() < max_chars.saturating_mul(4).max(4096) {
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
