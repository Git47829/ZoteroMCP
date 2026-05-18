//! Extract the PDF outline (bookmark tree) via lopdf.
//!
//! `lopdf::Document::load` reads the entire file and builds the full object
//! map in memory; on an 8 GB box a 100 MB PDF can push lopdf past 500 MB
//! heap. To keep `get_toc` cheap we (a) cap input file size, (b) load the
//! document at most once per call (via `probe_outline`), and (c) walk only
//! the `/Outlines` subtree — we never enumerate pages or touch content
//! streams.

use std::path::Path;

use lopdf::{Document, Object};
use slug::slugify;
use tracing::warn;

use crate::pdf::{SectionIndex, SectionIndexMap, TocEntry, TocSource, CACHE_SCHEMA_VERSION};
use crate::pdf::splitter::BOILERPLATE_TITLES;

/// Hard ceiling on PDF size we will hand to lopdf. Picked for ~8 GB
/// machines: a 40 MB PDF can still drive lopdf to 100–150 MB resident.
pub const MAX_PDF_BYTES: u64 = 40 * 1024 * 1024;

/// Single-load outline probe. Used by both `get_toc` and the converter
/// pipeline so each pays at most one `Document::load`.
pub enum OutlineProbe {
    /// Document parsed; bookmark entries collected (may be empty).
    Entries(Vec<TocEntry>),
    /// PDF is encrypted — caller decides how to surface this.
    Encrypted,
    /// File exceeds `MAX_PDF_BYTES`; we refused to load it.
    TooLarge,
    /// `Document::load` failed (malformed, IO error, etc.).
    LoadFailed,
}

/// Outcome of trying to derive a structural ToC from PDF bookmarks alone.
pub enum BookmarkOutcome {
    /// PDF parsed and at least one usable bookmark was found.
    Map(SectionIndexMap),
    /// PDF parsed but has no outline / only boilerplate entries.
    NoOutline,
    /// PDF is encrypted; we refuse to parse the body.
    Encrypted,
    /// File is over `MAX_PDF_BYTES`; skipped to protect RAM.
    TooLarge,
}

/// Open the PDF exactly once and return whatever outline we can derive.
pub fn probe_outline(pdf_path: &Path) -> OutlineProbe {
    if oversize(pdf_path) {
        return OutlineProbe::TooLarge;
    }
    let doc = match Document::load(pdf_path) {
        Ok(d) => d,
        Err(e) => {
            warn!(path=?pdf_path, error=%e, "lopdf load failed");
            return OutlineProbe::LoadFailed;
        }
    };
    if doc.is_encrypted() {
        warn!(path=?pdf_path, "encrypted PDF — skipping outline");
        return OutlineProbe::Encrypted;
    }
    OutlineProbe::Entries(walk_outline(&doc))
}

/// Build a SectionMap from PDF bookmarks alone — structure only, no
/// content. Single `Document::load` per call.
pub fn section_map_from_bookmarks(pdf_path: &Path) -> BookmarkOutcome {
    let entries = match probe_outline(pdf_path) {
        OutlineProbe::Entries(e) => e,
        OutlineProbe::Encrypted => return BookmarkOutcome::Encrypted,
        OutlineProbe::TooLarge => return BookmarkOutcome::TooLarge,
        OutlineProbe::LoadFailed => return BookmarkOutcome::NoOutline,
    };
    if entries.is_empty() {
        return BookmarkOutcome::NoOutline;
    }
    let sections: Vec<SectionIndex> = entries
        .into_iter()
        .filter(|e| {
            let lower = e.title.trim().to_ascii_lowercase();
            !BOILERPLATE_TITLES.iter().any(|b| lower == *b)
        })
        .map(|e| SectionIndex {
            id: e.id,
            title: e.title,
            level: e.level,
            word_count: 0,
            chunk_index: 0,
            byte_offset: 0,
            byte_len: 0,
            start_page: None,
            end_page: None,
        })
        .collect();
    if sections.is_empty() {
        return BookmarkOutcome::NoOutline;
    }
    BookmarkOutcome::Map(SectionIndexMap {
        sections,
        total_words: 0,
        source: TocSource::PdfBookmarks,
        md_relpath: None,
        schema_version: CACHE_SCHEMA_VERSION,
    })
}

fn oversize(pdf_path: &Path) -> bool {
    match std::fs::metadata(pdf_path) {
        Ok(meta) if meta.len() > MAX_PDF_BYTES => {
            warn!(path=?pdf_path, size=meta.len(), cap=MAX_PDF_BYTES, "PDF over size cap; skipping lopdf");
            true
        }
        _ => false,
    }
}

fn walk_outline(doc: &Document) -> Vec<TocEntry> {
    let Some(outlines_ref) = catalog_get(doc, b"Outlines") else {
        return vec![];
    };
    let Some(outlines_obj) = deref(doc, &outlines_ref) else {
        return vec![];
    };
    let Some(first) = outlines_obj.as_dict().ok().and_then(|d| d.get(b"First").ok()).cloned() else {
        return vec![];
    };
    let mut out = Vec::new();
    walk_siblings(doc, &first, 1, &mut out);
    out
}

fn walk_siblings(doc: &Document, start: &Object, level: u8, out: &mut Vec<TocEntry>) {
    let mut current = start.clone();
    while let Some(dict) = deref(doc, &current).and_then(|o| o.as_dict().ok()) {
        if let Some(title) = dict.get(b"Title").ok().and_then(decode_title) {
            out.push(TocEntry {
                id: slugify(&title),
                title,
                level,
                word_estimate: 0,
                start_page: None,
                end_page: None,
            });
        }

        if let Ok(first_child) = dict.get(b"First") {
            let child = first_child.clone();
            walk_siblings(doc, &child, level.saturating_add(1), out);
        }

        match dict.get(b"Next") {
            Ok(next) => current = next.clone(),
            Err(_) => break,
        }
    }
}

fn catalog_get(doc: &Document, key: &[u8]) -> Option<Object> {
    let catalog_id = doc.trailer.get(b"Root").ok()?.as_reference().ok()?;
    let cat = doc.get_object(catalog_id).ok()?.as_dict().ok()?;
    cat.get(key).ok().cloned()
}

fn deref<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    }
}

fn decode_title(obj: &Object) -> Option<String> {
    let bytes = match obj {
        Object::String(b, _) => b.clone(),
        _ => return None,
    };
    if bytes.starts_with(&[0xFE, 0xFF]) {
        // UTF-16BE BOM.
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    } else {
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn oversize_skips_large_files() {
        let mut path = std::env::temp_dir();
        path.push(format!("zotero-mcp-oversize-{}.pdf", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_PDF_BYTES + 1).unwrap();
        f.write_all(b"%PDF-1.4\n").ok();
        let outcome = section_map_from_bookmarks(&path);
        std::fs::remove_file(&path).ok();
        assert!(matches!(outcome, BookmarkOutcome::TooLarge));
    }

    #[test]
    fn missing_file_yields_load_failed() {
        let path = Path::new("/tmp/zotero-mcp-does-not-exist-xyz.pdf");
        assert!(matches!(probe_outline(path), OutlineProbe::LoadFailed));
        assert!(matches!(section_map_from_bookmarks(path), BookmarkOutcome::NoOutline));
    }
}
