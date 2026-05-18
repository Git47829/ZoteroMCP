//! PDF → Markdown → Section pipeline.

pub mod bookmarks;
pub mod cache;
pub mod converter;
pub mod splitter;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TocSource {
    PdfBookmarks,
    MarkdownHeadings,
    Chunked,
    NoPdf,
    FileMissing,
    Encrypted,
    NoConverter,
    /// PDF exceeds the in-process parse size cap; bookmark/structural
    /// extraction was skipped to protect RAM. Use `get_section` to fall
    /// back to the heavy converter (or rely on Zotero fulltext if any).
    TooLarge,
    /// Bookmarks/fulltext both unavailable and the heavy PDF→Markdown
    /// converter has not been run yet. Calling `get_section` will trigger
    /// conversion on demand; `get_toc` never does the heavy work itself.
    Pending,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TocEntry {
    pub id: String,
    pub title: String,
    pub level: u8,
    pub word_estimate: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_page: Option<u32>,
}

/// Persisted per-section metadata. Content lives in the sibling `.md`
/// file; `byte_offset` + `byte_len` slice into it. `byte_len = 0`
/// means "structural only" (bookmark-derived ToC with no extracted
/// text yet) — `get_section` must invoke the converter to materialise
/// the content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionIndex {
    pub id: String,
    pub title: String,
    pub level: u8,
    pub word_count: u32,
    #[serde(default)]
    pub chunk_index: u32,
    #[serde(default)]
    pub byte_offset: u64,
    #[serde(default)]
    pub byte_len: u64,
    /// 1-based PDF page on which this section starts. `None` when the
    /// converter produced no page sentinels (e.g. bookmark-only ToC or
    /// Zotero `fulltextContent` fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_page: Option<u32>,
    /// 1-based PDF page on which this section ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_page: Option<u32>,
}

/// Current cache schema. Bump when a change invalidates older caches.
/// v1 = adds page-tracking sentinels and start/end_page fields.
pub const CACHE_SCHEMA_VERSION: u32 = 1;

/// Cache file format. Tiny (~kB) — holds only structure + offsets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionIndexMap {
    pub sections: Vec<SectionIndex>,
    pub total_words: u32,
    pub source: TocSource,
    /// Path to the Markdown file the offsets point into, stored
    /// relative to the index file's parent directory. `None` when no
    /// content has been extracted yet (bookmark-only ToC).
    #[serde(default)]
    pub md_relpath: Option<String>,
    /// Cache schema version. Loaders treat `< CACHE_SCHEMA_VERSION` as
    /// stale and rebuild. Defaults to 0 for indices written before the
    /// field existed.
    #[serde(default)]
    pub schema_version: u32,
}

impl SectionIndexMap {
    pub fn toc(&self) -> Vec<TocEntry> {
        self.sections
            .iter()
            .map(|s| TocEntry {
                id: s.id.clone(),
                title: s.title.clone(),
                level: s.level,
                word_estimate: s.word_count,
                start_page: s.start_page,
                end_page: s.end_page,
            })
            .collect()
    }

    /// True when no `.md` content is available behind this index.
    pub fn is_structural_only(&self) -> bool {
        self.md_relpath.is_none()
    }
}
