//! get_toc MCP tool — cheap, never invokes the heavy PDF→Markdown converter.
//!
//! Resolution order:
//!   1. cached `.sections.json` index (built by earlier get_toc / get_section)
//!   2. (large PDFs only) Zotero `fulltextContent`
//!   3. PDF bookmarks (lopdf, single load, serialized) — structure only
//!   4. Zotero `fulltextContent` for small PDFs missing an outline
//!   5. `TooLarge` / `Pending` — nothing cheap available

use std::path::Path;
use std::sync::{Arc, Mutex};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;

use crate::config::Converter;
use crate::db::item::resolve_pdf_and_attachment_key;
use crate::db::search::{item_id_for_key, scalar_field};
use crate::pdf::bookmarks::{BookmarkOutcome, OutlineProbe, MAX_PDF_BYTES};
use crate::pdf::{
    bookmarks, cache, converter, splitter, SectionIndex, SectionIndexMap, TocSource,
    CACHE_SCHEMA_VERSION,
};
use crate::tools::AppState;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TocInput {
    pub key: String,
}

pub fn handle(state: &Arc<AppState>, input: TocInput) -> Value {
    let conn = state.conn.lock().expect("db mutex poisoned");

    let title = item_id_for_key(&conn, &input.key)
        .ok()
        .flatten()
        .and_then(|id| scalar_field(&conn, id, "title").ok().flatten())
        .unwrap_or_default();

    let (pdf, attachment_key) = match resolve_pdf_and_attachment_key(&conn, &state.config, &input.key) {
        Ok(Some(pair)) => pair,
        Ok(None) => return missing_pdf_response(&input.key, &title, TocSource::NoPdf),
        Err(e) => return json!({"error": e.to_string()}),
    };
    drop(conn);

    let template = state.config.cite_link_template.clone();

    if !pdf.exists() {
        return missing_pdf_response(&input.key, &title, TocSource::FileMissing);
    }

    // 1. cached index (structural-only OK for get_toc)
    if let Some(map) = cache::load_index(&pdf) {
        return toc_response(&input.key, &title, &map, &attachment_key, &template);
    }

    // 2. big PDFs: skip lopdf entirely; prefer Zotero's pre-indexed fulltext.
    let pdf_size = std::fs::metadata(&pdf).map(|m| m.len()).unwrap_or(0);
    let is_big = pdf_size > MAX_PDF_BYTES;
    if is_big {
        if let Some(map) = fulltext_index(&pdf, state, &input.key) {
            persist(&pdf, &map);
            return toc_response(&input.key, &title, &map, &attachment_key, &template);
        }
        return missing_pdf_response(&input.key, &title, TocSource::TooLarge);
    }

    // 3. bookmarks-only ToC. Serialised so two parallel get_toc calls
    //    don't both load the PDF; the second hits the cache.
    let outcome = {
        let _guard = state.bookmark_lock.lock().expect("bookmark mutex poisoned");
        if let Some(map) = cache::load_index(&pdf) {
            return toc_response(&input.key, &title, &map, &attachment_key, &template);
        }
        bookmarks::section_map_from_bookmarks(&pdf)
    };

    match outcome {
        BookmarkOutcome::Map(structural) => {
            persist(&pdf, &structural);
            toc_response(&input.key, &title, &structural, &attachment_key, &template)
        }
        BookmarkOutcome::Encrypted => {
            missing_pdf_response(&input.key, &title, TocSource::Encrypted)
        }
        BookmarkOutcome::TooLarge => {
            if let Some(map) = fulltext_index(&pdf, state, &input.key) {
                persist(&pdf, &map);
                return toc_response(&input.key, &title, &map, &attachment_key, &template);
            }
            missing_pdf_response(&input.key, &title, TocSource::TooLarge)
        }
        BookmarkOutcome::NoOutline => {
            if let Some(map) = fulltext_index(&pdf, state, &input.key) {
                persist(&pdf, &map);
                return toc_response(&input.key, &title, &map, &attachment_key, &template);
            }
            json!({
                "key": input.key,
                "title": title,
                "source": TocSource::Pending,
                "sections": [],
                "total_words": 0,
                "note": "No bookmarks or fulltext index available. Call get_section \
                         to trigger PDF→Markdown conversion on demand (slow, one-time).",
            })
        }
    }
}

pub(crate) enum ResolveError {
    Encrypted,
    NoConverter,
    Other(String),
}

/// Heavy-conversion pipeline used by `get_section`. A cached index with
/// `md_relpath = Some(_)` short-circuits. Held behind `conversion_lock`
/// so concurrent section requests don't fork parallel marker processes.
pub(crate) fn resolve_section_map(
    pdf: &Path,
    converter_cfg: Converter,
    conversion_lock: &Mutex<()>,
) -> std::result::Result<SectionIndexMap, ResolveError> {
    if let Some(cached) = cache::load_index(pdf) {
        if !cached.is_structural_only() {
            return Ok(cached);
        }
    }

    // Single lopdf load: probe outline and detect encryption together.
    let bookmark_entries = match bookmarks::probe_outline(pdf) {
        OutlineProbe::Entries(e) => e,
        OutlineProbe::Encrypted => return Err(ResolveError::Encrypted),
        OutlineProbe::TooLarge | OutlineProbe::LoadFailed => Vec::new(),
    };

    if converter_cfg == Converter::None {
        return Err(ResolveError::NoConverter);
    }

    // Re-check cache under the lock — another request may have just built it.
    let _guard = conversion_lock.lock().expect("conversion mutex poisoned");
    if let Some(cached) = cache::load_index(pdf) {
        if !cached.is_structural_only() {
            return Ok(cached);
        }
    }

    let outcome = match converter::convert(pdf, pdf.parent().unwrap_or(Path::new(".")), converter_cfg) {
        Ok(o) => o,
        Err(e) => {
            warn!(error=%e, "converter failed");
            return Err(ResolveError::Other(e.to_string()));
        }
    };

    let md_rel = cache::md_relpath_for(pdf, &outcome.md_path).ok_or_else(|| {
        ResolveError::Other(format!(
            "could not derive md path relative to {}",
            pdf.display()
        ))
    })?;
    let map = splitter::build_section_map(&outcome.md_path, &bookmark_entries, md_rel)
        .map_err(|e| ResolveError::Other(e.to_string()))?;

    if let Err(e) = cache::save_index(pdf, &map) {
        warn!(error=%e, "failed to persist section index; serving from memory");
    }
    Ok(map)
}

/// Build a SectionIndexMap from Zotero's `fulltextContent` table. The
/// text is written to a sibling `.fulltext.md` so the index can
/// reference it via byte offsets — same access path as the converter
/// output, no in-memory text duplication on read.
fn fulltext_index(pdf: &Path, state: &Arc<AppState>, key: &str) -> Option<SectionIndexMap> {
    let text = fulltext_text(state, key)?;
    let stem = pdf.file_stem()?.to_string_lossy().into_owned();
    let dir = pdf.parent()?;
    let md_name = format!("{stem}.fulltext.md");
    let md_path = dir.join(&md_name);
    if let Err(e) = std::fs::write(&md_path, text.as_bytes()) {
        warn!(?md_path, error=%e, "failed to write fulltext mirror; skipping cache");
        return None;
    }
    let len = text.len() as u64;
    let words = text.split_whitespace().count() as u32;
    Some(SectionIndexMap {
        sections: vec![SectionIndex {
            id: "full-text".into(),
            title: "Full Text".into(),
            level: 1,
            word_count: words,
            chunk_index: 0,
            byte_offset: 0,
            byte_len: len,
            // Zotero's fulltextContent has no per-page offsets.
            start_page: None,
            end_page: None,
        }],
        total_words: words,
        source: TocSource::NoConverter,
        md_relpath: Some(md_name),
        schema_version: CACHE_SCHEMA_VERSION,
    })
}

fn fulltext_text(state: &Arc<AppState>, key: &str) -> Option<String> {
    let conn = state.conn.lock().expect("db mutex poisoned");
    let parent_id = item_id_for_key(&conn, key).ok().flatten()?;
    let text: String = conn
        .query_row(
            r#"SELECT fc.content FROM itemAttachments a
               JOIN fulltextContent fc ON fc.itemID = a.itemID
               WHERE a.parentItemID = ? AND a.contentType = 'application/pdf'
               LIMIT 1"#,
            [parent_id],
            |r| r.get::<_, String>(0),
        )
        .ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn persist(pdf: &Path, map: &SectionIndexMap) {
    if let Err(e) = cache::save_index(pdf, map) {
        warn!(error=%e, "failed to persist section index; serving from memory");
    }
}

fn toc_response(
    key: &str,
    title: &str,
    map: &SectionIndexMap,
    attachment_key: &str,
    cite_link_template: &str,
) -> Value {
    let sections: Vec<Value> = map
        .toc()
        .into_iter()
        .map(|entry| {
            let cite_link = entry
                .start_page
                .map(|p| render_cite_link(cite_link_template, attachment_key, p));
            let cite_markdown = cite_link.as_ref().map(|url| {
                let page_part = match (entry.start_page, entry.end_page) {
                    (Some(s), Some(e)) if e > s => format!("p.{s}–{e}"),
                    (Some(s), _) => format!("p.{s}"),
                    _ => String::new(),
                };
                if page_part.is_empty() {
                    format!("[{}]({})", entry.title, url)
                } else {
                    format!("[{} ({})]({})", entry.title, page_part, url)
                }
            });
            let mut v = json!({
                "id": entry.id,
                "title": entry.title,
                "level": entry.level,
                "word_estimate": entry.word_estimate,
            });
            if let Some(p) = entry.start_page {
                v["start_page"] = json!(p);
            }
            if let Some(p) = entry.end_page {
                v["end_page"] = json!(p);
            }
            if let Some(link) = cite_link {
                v["cite_link"] = json!(link);
            }
            if let Some(md) = cite_markdown {
                v["cite_markdown"] = json!(md);
            }
            v
        })
        .collect();

    json!({
        "key": key,
        "title": title,
        "source": map.source,
        "sections": sections,
        "total_words": map.total_words,
        "attachment_key": attachment_key,
    })
}

fn render_cite_link(template: &str, attachment_key: &str, page: u32) -> String {
    template
        .replace("{attachment_key}", attachment_key)
        .replace("{page}", &page.to_string())
}

fn missing_pdf_response(key: &str, title: &str, source: TocSource) -> Value {
    json!({
        "key": key,
        "title": title,
        "source": source,
        "sections": [],
        "total_words": 0,
    })
}
