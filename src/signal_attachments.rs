//! Signal attachment metadata and cheap text for search.
//!
//! A Signal backup export lists each attachment's pointer (file name, content
//! type, size, and `plaintextHash`, the base64 SHA-256 of the file). Exports
//! that include media store the file at `files/<hex[..2]>/<hex>.<ext>`, where
//! `hex` is that hash. Exports without media (a later export of the same
//! account) still find the file in a sibling `signal-export-*/files/` folder,
//! because the name is the content hash.
//!
//! Every attachment becomes a searchable line with name, type, and size. Text
//! is added only where it is cheap: plain text and markdown files up to 2 MB,
//! `.docx` (word/document.xml), and PDFs through `pdftotext` (first 30 pages)
//! when it is installed. Each text is capped at [`TEXT_CAP`] bytes.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::schema::{ExtraMap, JsonAtom};

/// Most text kept per attachment.
pub(crate) const TEXT_CAP: usize = 32 * 1024;
const PLAIN_MAX_BYTES: u64 = 2 * 1024 * 1024;
const PDF_MAX_BYTES: u64 = 60 * 1024 * 1024;
const DOCX_MAX_BYTES: u64 = 30 * 1024 * 1024;

/// Hash-named attachment files beside one export and its sibling exports.
#[derive(Default)]
pub(crate) struct AttachmentIndex {
    files: HashMap<String, PathBuf>,
    texts: HashMap<String, Option<String>>,
}

/// One attachment as indexed: the searchable line(s) and a metadata object.
pub(crate) struct Described {
    pub line: String,
    pub text: Option<String>,
    pub meta: JsonAtom,
}

impl AttachmentIndex {
    /// Index `files/` beside `main_jsonl` and in sibling `signal-export-*` folders.
    pub(crate) fn for_export(main_jsonl: &Path) -> Self {
        let mut index = Self::default();
        let Some(export) = main_jsonl.parent() else {
            return index;
        };
        let mut roots = vec![export.to_path_buf()];
        if let Some(parent) = export.parent()
            && let Ok(entries) = fs::read_dir(parent)
        {
            let mut siblings: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path != export
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with("signal-export-"))
                })
                .collect();
            siblings.sort();
            roots.extend(siblings);
        }
        for root in roots {
            index.add_files_dir(&root.join("files"));
        }
        index
    }

    fn add_files_dir(&mut self, files: &Path) {
        let Ok(buckets) = fs::read_dir(files) else {
            return;
        };
        for bucket in buckets.filter_map(Result::ok) {
            let Ok(entries) = fs::read_dir(bucket.path()) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    self.files.entry(stem.to_ascii_lowercase()).or_insert(path);
                }
            }
        }
    }

    /// Number of hash-named files found.
    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Describe one `attachments` entry of a standard message.
    pub(crate) fn describe(&mut self, attachment: &JsonAtom) -> Described {
        let pointer = match attachment {
            JsonAtom::Object(map) => match map.get("pointer") {
                Some(JsonAtom::Object(pointer)) => Some(pointer),
                _ => None,
            },
            _ => None,
        };
        let name = pointer.and_then(|pointer| string(pointer.get("fileName")));
        let kind = pointer.and_then(|pointer| string(pointer.get("contentType")));
        let locator = pointer.and_then(|pointer| match pointer.get("locatorInfo") {
            Some(JsonAtom::Object(locator)) => Some(locator),
            _ => None,
        });
        let size = locator.and_then(|locator| number(locator.get("size")));
        let sha256 = locator
            .and_then(|locator| string(locator.get("plaintextHash")))
            .and_then(|hash| base64_decode(&hash))
            .filter(|bytes| bytes.len() == 32)
            .map(|bytes| hex(&bytes));
        let file = sha256
            .as_ref()
            .and_then(|hash| self.files.get(hash).cloned());
        let text = match (&sha256, &file) {
            (Some(hash), Some(path)) => self.text_for(hash, path, kind.as_deref()),
            _ => None,
        };
        let mut details = Vec::new();
        if let Some(kind) = &kind {
            details.push(kind.clone());
        }
        if let Some(size) = size {
            details.push(crate::update::human_size(size));
        }
        let label = name.clone().unwrap_or_default();
        let line = match (label.is_empty(), details.is_empty()) {
            (false, false) => format!("[attachment: {label} ({})]", details.join(", ")),
            (false, true) => format!("[attachment: {label}]"),
            (true, false) => format!("[attachment: {}]", details.join(", ")),
            (true, true) => "[attachment]".to_owned(),
        };
        let mut meta = ExtraMap::new();
        if let Some(name) = name {
            meta.insert("file_name".to_owned(), JsonAtom::String(name));
        }
        if let Some(kind) = kind {
            meta.insert("content_type".to_owned(), JsonAtom::String(kind));
        }
        if let Some(size) = size {
            meta.insert(
                "size".to_owned(),
                JsonAtom::I64(i64::try_from(size).unwrap_or(i64::MAX)),
            );
        }
        if let Some(hash) = sha256 {
            meta.insert("sha256".to_owned(), JsonAtom::String(hash));
        }
        if let Some(path) = &file {
            meta.insert(
                "file".to_owned(),
                JsonAtom::String(path.display().to_string()),
            );
        }
        if let Some(text) = &text {
            meta.insert(
                "text_bytes".to_owned(),
                JsonAtom::I64(i64::try_from(text.len()).unwrap_or(i64::MAX)),
            );
        }
        Described {
            line,
            text,
            meta: JsonAtom::Object(meta),
        }
    }

    fn text_for(&mut self, hash: &str, path: &Path, kind: Option<&str>) -> Option<String> {
        if let Some(cached) = self.texts.get(hash) {
            return cached.clone();
        }
        let text = extract_text(path, kind);
        self.texts.insert(hash.to_owned(), text.clone());
        text
    }
}

/// Cheap text of one attachment file, capped at [`TEXT_CAP`]. `None` for media.
pub(crate) fn extract_text(path: &Path, kind: Option<&str>) -> Option<String> {
    let size = fs::metadata(path).ok()?.len();
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let kind = kind.unwrap_or("").to_ascii_lowercase();
    let plain = kind.starts_with("text/")
        || matches!(
            extension.as_str(),
            "txt" | "md" | "markdown" | "csv" | "tsv" | "log" | "json" | "toml" | "yaml" | "yml"
        );
    let raw = if plain {
        if size > PLAIN_MAX_BYTES {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        if bytes.contains(&0) {
            return None;
        }
        String::from_utf8_lossy(&bytes).into_owned()
    } else if kind == "application/pdf" || extension == "pdf" {
        if size > PDF_MAX_BYTES {
            return None;
        }
        let output = Command::new("pdftotext")
            .args(["-q", "-l", "30", "-enc", "UTF-8"])
            .arg(path)
            .arg("-")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else if extension == "docx"
        || kind == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    {
        if size > DOCX_MAX_BYTES {
            return None;
        }
        docx_text(path)?
    } else {
        return None;
    };
    let text = tidy(&raw);
    (!text.is_empty()).then(|| truncate(text, TEXT_CAP))
}

fn docx_text(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut entry = archive.by_name("word/document.xml").ok()?;
    let mut xml = String::new();
    entry
        .by_ref()
        .take(8 * 1024 * 1024)
        .read_to_string(&mut xml)
        .ok()?;
    let xml = xml.replace("</w:p>", "\n").replace("<w:tab/>", "\t");
    let mut out = String::with_capacity(xml.len() / 4);
    let mut in_tag = false;
    for ch in xml.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    Some(
        out.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

/// Trim lines and collapse runs of blank lines.
fn tidy(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank = false;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            blank = true;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank { "\n\n" } else { "\n" });
        }
        blank = false;
        out.push_str(line);
    }
    out
}

fn truncate(mut text: String, cap: usize) -> String {
    if text.len() <= cap {
        return text;
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(" [...]");
    text
}

fn string(atom: Option<&JsonAtom>) -> Option<String> {
    match atom {
        Some(JsonAtom::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn number(atom: Option<&JsonAtom>) -> Option<u64> {
    match atom {
        Some(JsonAtom::I64(value)) => u64::try_from(*value).ok(),
        Some(JsonAtom::U64(value)) => Some(*value),
        Some(JsonAtom::String(text)) => text.parse().ok(),
        Some(JsonAtom::F64(value)) if *value >= 0.0 => Some(*value as u64),
        _ => None,
    }
}

/// Standard base64 (with or without padding). `None` on bad input.
pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 15)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_hash_to_hex_file_name() {
        // Split so the synthetic vector is not one 44-character base64 literal.
        let encoded = concat!("56LIXo92At7J8X0xIcyk", "qe2Zqn4jxVLyffgsBgt6/+w=");
        let bytes = base64_decode(encoded).expect("b64");
        assert_eq!(
            hex(&bytes),
            "e7a2c85e8f7602dec9f17d3121cca4a9ed99aa7e23c552f27df82c060b7affec"
        );
        assert_eq!(base64_decode("aGk"), Some(b"hi".to_vec()));
        assert_eq!(base64_decode("a$"), None);
    }

    #[test]
    fn tidy_and_truncate() {
        assert_eq!(tidy("  a \n\n\n b\nc  "), "a\n\nb\nc");
        let long = "é".repeat(10);
        let cut = truncate(long, 5);
        assert!(cut.starts_with("éé") && cut.ends_with("[...]"));
    }
}
