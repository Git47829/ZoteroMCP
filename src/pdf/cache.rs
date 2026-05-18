//! `.sections.json` index reading/writing + slice reads from the
//! sibling `.md` file.
//!
//! The cache file is intentionally tiny: a list of `SectionIndex`
//! entries (id, title, byte offsets into the `.md` file). Content is
//! never duplicated. `get_section` reads only the bytes it needs.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tracing::warn;

use crate::error::{Result, ZoteroError};
use crate::pdf::{SectionIndex, SectionIndexMap, CACHE_SCHEMA_VERSION};

/// Sibling `.sections.json` path for a given PDF.
pub fn section_map_path(pdf_path: &Path) -> PathBuf {
    let stem = pdf_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "section".into());
    let dir = pdf_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("{stem}.sections.json"))
}

/// Load the index. Returns `None` when the file is absent, malformed,
/// in the legacy full-content format, or has a `schema_version` older
/// than `CACHE_SCHEMA_VERSION` (in all those cases the file is purged
/// so the next call rebuilds via the converter).
pub fn load_index(pdf_path: &Path) -> Option<SectionIndexMap> {
    let path = section_map_path(pdf_path);
    let bytes = std::fs::read(&path).ok()?;
    match serde_json::from_slice::<SectionIndexMap>(&bytes) {
        Ok(map) => {
            if map.schema_version < CACHE_SCHEMA_VERSION {
                warn!(
                    ?path,
                    found = map.schema_version,
                    expected = CACHE_SCHEMA_VERSION,
                    "section index is older than current schema; deleting"
                );
                let _ = std::fs::remove_file(&path);
                return None;
            }
            Some(map)
        }
        Err(e) => {
            // Legacy full-content caches deserialize as the new format
            // too (extra `content` fields are ignored), so they end up
            // here only if the JSON structure changed. Purge and let
            // the next call rebuild.
            warn!(?path, error=%e, "section index parse failed; deleting");
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

pub fn save_index(pdf_path: &Path, map: &SectionIndexMap) -> Result<()> {
    let path = section_map_path(pdf_path);
    // Stamp the current schema version on the way out, regardless of
    // what the in-memory value was.
    let mut to_write = map.clone();
    to_write.schema_version = CACHE_SCHEMA_VERSION;
    // Compact JSON, not pretty — saves ~3-4× disk + parse cost.
    let json = serde_json::to_vec(&to_write)
        .map_err(|e| ZoteroError::Cache(format!("serialize: {e}")))?;
    std::fs::write(&path, json).map_err(|e| ZoteroError::Cache(format!("write {path:?}: {e}")))
}

/// Read just the bytes for one section out of the cached `.md` file.
/// The map's `md_relpath` is resolved against the PDF's parent directory.
pub fn read_section(pdf_path: &Path, map: &SectionIndexMap, idx: &SectionIndex) -> Result<String> {
    let md_rel = map.md_relpath.as_deref().ok_or_else(|| ZoteroError::Cache(
        "section index has no .md file (structural-only); converter must run first".into(),
    ))?;
    let dir = pdf_path.parent().unwrap_or_else(|| Path::new("."));
    let md_path = dir.join(md_rel);

    let mut file = File::open(&md_path)
        .map_err(|e| ZoteroError::Cache(format!("open {md_path:?}: {e}")))?;
    file.seek(SeekFrom::Start(idx.byte_offset))
        .map_err(|e| ZoteroError::Cache(format!("seek {md_path:?}: {e}")))?;
    let mut buf = vec![0u8; idx.byte_len as usize];
    file.read_exact(&mut buf)
        .map_err(|e| ZoteroError::Cache(format!("read {md_path:?}: {e}")))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Sibling Markdown path for a PDF (the converter's canonical output
/// location when nested under marker's per-pdf directory or flat).
pub fn md_relpath_for(pdf_path: &Path, md_path: &Path) -> Option<String> {
    let dir = pdf_path.parent()?;
    md_path
        .strip_prefix(dir)
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .or_else(|| md_path.file_name().and_then(|n| n.to_str().map(str::to_string)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::TocSource;

    fn tmp_paths(name: &str) -> (PathBuf, PathBuf) {
        let mut pdf = std::env::temp_dir();
        pdf.push(format!("zotero-mcp-test-{}-{name}.pdf", std::process::id()));
        let md = pdf.with_file_name(format!("{name}.md"));
        (pdf, md)
    }

    fn fake_map(md_rel: &str) -> SectionIndexMap {
        SectionIndexMap {
            sections: vec![
                SectionIndex {
                    id: "intro".into(),
                    title: "Intro".into(),
                    level: 1,
                    word_count: 3,
                    chunk_index: 0,
                    byte_offset: 0,
                    byte_len: 13,
                    start_page: Some(1),
                    end_page: Some(1),
                },
                SectionIndex {
                    id: "methods".into(),
                    title: "Methods".into(),
                    level: 1,
                    word_count: 4,
                    chunk_index: 0,
                    byte_offset: 13,
                    byte_len: 18,
                    start_page: Some(2),
                    end_page: Some(3),
                },
            ],
            total_words: 7,
            source: TocSource::MarkdownHeadings,
            md_relpath: Some(md_rel.into()),
            schema_version: CACHE_SCHEMA_VERSION,
        }
    }

    #[test]
    fn roundtrip_index_and_slice_read() {
        let (pdf, md) = tmp_paths("idx");
        let md_rel = md.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(&md, "intro body!!\nmethods body 4w!!\n").unwrap();
        let map = fake_map(&md_rel);
        save_index(&pdf, &map).unwrap();
        let loaded = load_index(&pdf).unwrap();
        assert_eq!(loaded.sections.len(), 2);
        let intro = read_section(&pdf, &loaded, &loaded.sections[0]).unwrap();
        assert_eq!(intro, "intro body!!\n");
        let methods = read_section(&pdf, &loaded, &loaded.sections[1]).unwrap();
        assert_eq!(methods, "methods body 4w!!\n");
        std::fs::remove_file(section_map_path(&pdf)).ok();
        std::fs::remove_file(&md).ok();
    }

    #[test]
    fn missing_cache_returns_none() {
        let (pdf, _) = tmp_paths("nope");
        assert!(load_index(&pdf).is_none());
    }

    #[test]
    fn malformed_cache_is_purged() {
        let (pdf, _) = tmp_paths("bad");
        let cache = section_map_path(&pdf);
        std::fs::write(&cache, b"not json at all").unwrap();
        assert!(load_index(&pdf).is_none());
        assert!(!cache.exists(), "malformed cache should be deleted");
    }

    #[test]
    fn structural_only_section_read_errors() {
        let (pdf, _) = tmp_paths("struct");
        let map = SectionIndexMap {
            sections: vec![SectionIndex {
                id: "x".into(),
                title: "X".into(),
                level: 1,
                word_count: 0,
                chunk_index: 0,
                byte_offset: 0,
                byte_len: 0,
                start_page: None,
                end_page: None,
            }],
            total_words: 0,
            source: TocSource::PdfBookmarks,
            md_relpath: None,
            schema_version: CACHE_SCHEMA_VERSION,
        };
        assert!(read_section(&pdf, &map, &map.sections[0]).is_err());
    }

    #[test]
    fn legacy_cache_without_version_rebuilds() {
        let (pdf, _) = tmp_paths("legacy");
        let cache = section_map_path(&pdf);
        // Hand-written legacy JSON: no schema_version, no page fields.
        let legacy = serde_json::json!({
            "sections": [{
                "id": "x", "title": "X", "level": 1, "word_count": 0
            }],
            "total_words": 0,
            "source": "markdown_headings",
            "md_relpath": "x.md"
        });
        std::fs::write(&cache, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(load_index(&pdf).is_none());
        assert!(!cache.exists(), "stale-version cache should be deleted");
    }

    #[test]
    fn save_index_stamps_current_schema_version() {
        let (pdf, md) = tmp_paths("stamp");
        let md_rel = md.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(&md, "body").unwrap();
        // Caller hands us schema_version 0; save_index must stamp 1.
        let mut map = fake_map(&md_rel);
        map.schema_version = 0;
        save_index(&pdf, &map).unwrap();
        let loaded = load_index(&pdf).expect("should be readable after stamp");
        assert_eq!(loaded.schema_version, CACHE_SCHEMA_VERSION);
        assert_eq!(loaded.sections[0].start_page, Some(1));
        std::fs::remove_file(section_map_path(&pdf)).ok();
        std::fs::remove_file(&md).ok();
    }
}
