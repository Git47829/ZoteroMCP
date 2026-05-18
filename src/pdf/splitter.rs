//! Split a cached Markdown document into a tiny index of section
//! offsets. Content stays on disk; the index points into the `.md`
//! file via byte ranges. No section bodies are cloned into RAM.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use regex::Regex;
use slug::slugify;
use tracing::warn;

use crate::error::{Result, ZoteroError};
use crate::pdf::{SectionIndex, SectionIndexMap, TocEntry, TocSource, CACHE_SCHEMA_VERSION};

/// HTML-comment sentinel emitted by the converter at each page boundary
/// in the cached `.md`. Form: `<!--ZMCP_PAGE:N-->`, 1-based. Survives
/// `clean_markdown` (line-keep rule) and pulldown-cmark (emitted as
/// `Event::Html` and ignored by the heading walk). The splitter scans
/// for these once per markdown file to build a `(byte_offset, page)`
/// table for `page_at`.
pub const PAGE_SENTINEL_PREFIX: &str = "<!--ZMCP_PAGE:";

fn page_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<!--ZMCP_PAGE:(\d+)-->").expect("page marker regex"))
}

/// Scan the markdown once for `<!--ZMCP_PAGE:N-->` sentinels and
/// return `(byte_offset_of_sentinel, page_number)` pairs in document
/// order. Empty when the converter did not emit page metadata.
pub fn extract_page_marks(md: &str) -> Vec<(usize, u32)> {
    page_marker_re()
        .captures_iter(md)
        .filter_map(|cap| {
            let m = cap.get(0)?;
            let n: u32 = cap.get(1)?.as_str().parse().ok()?;
            Some((m.start(), n))
        })
        .collect()
}

/// Page number containing `offset`, given a sorted marks table. Returns
/// `None` when the table is empty (no page sentinels in the document).
pub fn page_at(offset: usize, marks: &[(usize, u32)]) -> Option<u32> {
    if marks.is_empty() {
        return None;
    }
    let idx = marks.partition_point(|(o, _)| *o <= offset);
    if idx == 0 {
        // Offset lies before the first sentinel — assume page 1 (the
        // converter places the first sentinel between pages 1 and 2).
        Some(1)
    } else {
        Some(marks[idx - 1].1)
    }
}

pub const BOILERPLATE_TITLES: &[&str] = &[
    "references",
    "bibliography",
    "acknowledgements",
    "acknowledgments",
    "funding",
    "conflict of interest",
    "disclosure",
    "appendix",
];

const CHUNK_TARGET_WORDS: usize = 1000;
/// Sections longer than this get split into labelled sub-chunks at cache
/// build time. Picked so a default `get_section` call (max_words = 2000)
/// can usually return a sub-chunk whole.
const SECTION_SPLIT_THRESHOLD: usize = 3000;
/// Cleaning the repeated-header heuristic costs an extra pass + a
/// HashMap of every short line. Skip it on small documents where the
/// signal-to-noise win is negligible.
const CLEAN_HEURISTIC_MIN_LINES: usize = 2000;

/// Build a `SectionIndexMap` from the on-disk `.md` file. `bookmarks`
/// is an optional structural hint — when non-empty the split is the
/// same but the result's `source` is flagged as `PdfBookmarks` for the
/// caller. `md_relpath` is the path stored in the index (relative to
/// the PDF's directory) so `cache::read_section` can resolve it later.
pub fn build_section_map(
    md_path: &Path,
    bookmarks: &[TocEntry],
    md_relpath: String,
) -> Result<SectionIndexMap> {
    let raw = std::fs::read_to_string(md_path).map_err(ZoteroError::Io)?;
    let cleaned = clean_markdown(&raw);
    // Persist the cleaned text back so byte offsets in the index match
    // what `read_section` will retrieve. Only writes when cleaning
    // actually changed something.
    if cleaned.len() != raw.len() {
        if let Err(e) = std::fs::write(md_path, &cleaned) {
            warn!(?md_path, error=%e, "failed to persist cleaned markdown; offsets may drift");
        }
    }
    let mut map = build_from_str(&cleaned, bookmarks);
    map.md_relpath = Some(md_relpath);
    Ok(map)
}

pub fn build_from_str(md: &str, bookmarks: &[TocEntry]) -> SectionIndexMap {
    let marks = extract_page_marks(md);
    let sections = split_by_headings(md, &marks);
    if !sections.is_empty() {
        let sections = split_oversize(sections, SECTION_SPLIT_THRESHOLD, md, &marks);
        let total_words = sections.iter().map(|s| s.word_count).sum();
        let source = if bookmarks.is_empty() {
            TocSource::MarkdownHeadings
        } else {
            TocSource::PdfBookmarks
        };
        return SectionIndexMap {
            sections,
            total_words,
            source,
            md_relpath: None,
            schema_version: CACHE_SCHEMA_VERSION,
        };
    }
    chunk_by_words(md, &marks)
}

fn split_oversize(
    sections: Vec<SectionIndex>,
    threshold: usize,
    md: &str,
    marks: &[(usize, u32)],
) -> Vec<SectionIndex> {
    let mut out = Vec::with_capacity(sections.len());
    for section in sections {
        if (section.word_count as usize) <= threshold {
            out.push(section);
            continue;
        }
        // Walk the section's slice and cut at every Nth word boundary.
        let slice_start = section.byte_offset as usize;
        let slice_end = slice_start + section.byte_len as usize;
        let slice = &md[slice_start..slice_end];
        let chunk_ranges = word_chunk_ranges(slice, threshold);
        let total_chunks = chunk_ranges.len();
        for (i, (rel_start, rel_end, words)) in chunk_ranges.into_iter().enumerate() {
            let suffix = format!(" ({}/{})", i + 1, total_chunks);
            let abs_start = slice_start + rel_start;
            let abs_last = (slice_start + rel_end).saturating_sub(1).max(abs_start);
            out.push(SectionIndex {
                id: format!("{}-{}", section.id, i + 1),
                title: format!("{}{suffix}", section.title),
                level: section.level,
                word_count: words as u32,
                chunk_index: i as u32,
                byte_offset: abs_start as u64,
                byte_len: (rel_end - rel_start) as u64,
                start_page: page_at(abs_start, marks),
                end_page: page_at(abs_last, marks),
            });
        }
    }
    out
}

/// Returns `(start, end, word_count)` byte ranges into `slice`,
/// each containing at most `threshold` words. End is the byte just
/// after the last word's last byte.
fn word_chunk_ranges(slice: &str, threshold: usize) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut chunk_start: Option<usize> = None;
    let mut chunk_words = 0usize;
    let mut last_word_end = 0usize;
    let mut in_word = false;
    for (i, b) in slice.bytes().enumerate() {
        let ws = matches!(b, b' ' | b'\t' | b'\n' | b'\r');
        if !ws {
            if !in_word {
                in_word = true;
                if chunk_start.is_none() {
                    chunk_start = Some(i);
                }
            }
        } else if in_word {
            in_word = false;
            last_word_end = i;
            chunk_words += 1;
            if chunk_words >= threshold {
                let s = chunk_start.take().unwrap();
                out.push((s, last_word_end, chunk_words));
                chunk_words = 0;
            }
        }
    }
    if in_word {
        last_word_end = slice.len();
        chunk_words += 1;
    }
    if chunk_words > 0 {
        let s = chunk_start.unwrap_or(0);
        out.push((s, last_word_end, chunk_words));
    }
    out
}

fn split_by_headings(md: &str, marks: &[(usize, u32)]) -> Vec<SectionIndex> {
    // Only headings matter; disable every other feature to save cycles
    // and allocations in pulldown-cmark.
    let parser = Parser::new_ext(md, Options::empty());
    let mut sections: Vec<SectionIndex> = Vec::new();
    let mut current_title: Option<String> = None;
    let mut current_level: u8 = 1;
    let mut current_start: Option<usize> = None;
    let mut in_heading_text = false;
    let mut heading_text_buf = String::new();
    let mut id_counts: HashMap<String, u32> = HashMap::new();

    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if let Some(title) = current_title.take() {
                    let start = current_start.unwrap_or(0);
                    let end = range.start;
                    flush_section(
                        &mut sections,
                        &title,
                        current_level,
                        md,
                        start,
                        end,
                        &mut id_counts,
                        marks,
                    );
                }
                current_level = heading_to_u8(level);
                in_heading_text = true;
                heading_text_buf.clear();
                current_start = Some(range.end);
            }
            Event::End(TagEnd::Heading(_)) => {
                let title = heading_text_buf.trim().to_string();
                current_title = Some(title);
                in_heading_text = false;
                current_start = Some(range.end);
            }
            Event::Text(t) | Event::Code(t) if in_heading_text => {
                heading_text_buf.push_str(&t);
            }
            _ => {}
        }
    }
    if let Some(title) = current_title.take() {
        let start = current_start.unwrap_or(0);
        flush_section(
            &mut sections,
            &title,
            current_level,
            md,
            start,
            md.len(),
            &mut id_counts,
            marks,
        );
    }
    sections
}

#[allow(clippy::too_many_arguments)]
fn flush_section(
    out: &mut Vec<SectionIndex>,
    title: &str,
    level: u8,
    md: &str,
    start: usize,
    end: usize,
    id_counts: &mut HashMap<String, u32>,
    marks: &[(usize, u32)],
) {
    let trimmed_title = title.trim();
    if is_boilerplate(trimmed_title) {
        return;
    }
    // Trim leading/trailing whitespace from the byte slice without
    // copying it. Adjusts the offsets.
    let raw = &md[start..end];
    let lead = raw.len() - raw.trim_start().len();
    let trail = raw.len() - raw.trim_end().len();
    let trimmed_start = start + lead;
    let trimmed_end = end.saturating_sub(trail);
    let body = &md[trimmed_start..trimmed_end];
    if body.is_empty() && trimmed_title.is_empty() {
        return;
    }
    let base_id = slugify(trimmed_title);
    let id = uniquify(id_counts, if base_id.is_empty() { "section".to_string() } else { base_id });
    let words = count_words(body) as u32;
    let last_byte = trimmed_end.saturating_sub(1).max(trimmed_start);
    out.push(SectionIndex {
        id,
        title: trimmed_title.to_string(),
        level,
        word_count: words,
        chunk_index: 0,
        byte_offset: trimmed_start as u64,
        byte_len: (trimmed_end - trimmed_start) as u64,
        start_page: page_at(trimmed_start, marks),
        end_page: page_at(last_byte, marks),
    });
}

fn uniquify(counts: &mut HashMap<String, u32>, base: String) -> String {
    let entry = counts.entry(base.clone()).or_insert(0);
    *entry += 1;
    if *entry == 1 { base } else { format!("{base}-{entry}") }
}

fn chunk_by_words(md: &str, marks: &[(usize, u32)]) -> SectionIndexMap {
    let ranges = word_chunk_ranges(md, CHUNK_TARGET_WORDS);
    let total: usize = ranges.iter().map(|(_, _, w)| *w).sum();
    if ranges.is_empty() {
        return SectionIndexMap {
            sections: vec![],
            total_words: 0,
            source: TocSource::Chunked,
            md_relpath: None,
            schema_version: CACHE_SCHEMA_VERSION,
        };
    }
    let n = ranges.len();
    let sections = ranges
        .into_iter()
        .enumerate()
        .map(|(i, (s, e, w))| {
            let last = e.saturating_sub(1).max(s);
            SectionIndex {
                id: format!("part-{}", i + 1),
                title: format!("Part {} of {}", i + 1, n),
                level: 1,
                word_count: w as u32,
                chunk_index: i as u32,
                byte_offset: s as u64,
                byte_len: (e - s) as u64,
                start_page: page_at(s, marks),
                end_page: page_at(last, marks),
            }
        })
        .collect();
    SectionIndexMap {
        sections,
        total_words: total as u32,
        source: TocSource::Chunked,
        md_relpath: None,
        schema_version: CACHE_SCHEMA_VERSION,
    }
}

fn count_words(s: &str) -> usize {
    s.split_whitespace().count()
}

fn is_boilerplate(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    BOILERPLATE_TITLES.iter().any(|b| lower == *b)
}

fn heading_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Strip null bytes, lone page-number lines, and repeated short
/// headers (>3 occurrences). Single-pass on small docs; two-pass with
/// header tallying only on docs above `CLEAN_HEURISTIC_MIN_LINES`.
pub fn clean_markdown(raw: &str) -> String {
    let line_count = raw.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
    let mut out = String::with_capacity(raw.len());

    if line_count < CLEAN_HEURISTIC_MIN_LINES {
        // Cheap path: drop nulls + lone integers in one walk.
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with(PAGE_SENTINEL_PREFIX) {
                // Always preserve page sentinels — they carry citation
                // metadata for the splitter.
                push_line_without_nulls(&mut out, line);
                out.push('\n');
                continue;
            }
            if trimmed.parse::<u32>().is_ok() {
                continue;
            }
            push_line_without_nulls(&mut out, line);
            out.push('\n');
        }
        return out;
    }

    // Heavy path: tally short lines, then drop the repeats. Page
    // sentinels are excluded from the tally so they never fall under
    // the repeated-header axe.
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(PAGE_SENTINEL_PREFIX) {
            continue;
        }
        if !trimmed.is_empty() && trimmed.len() <= 40 {
            *counts.entry(trimmed).or_insert(0) += 1;
        }
    }
    let drop_lines: std::collections::HashSet<&str> = counts
        .iter()
        .filter(|(_, n)| **n > 3)
        .map(|(k, _)| *k)
        .collect();
    if !drop_lines.is_empty() {
        warn!(count = drop_lines.len(), "dropping repeated header lines");
    }
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(PAGE_SENTINEL_PREFIX) {
            push_line_without_nulls(&mut out, line);
            out.push('\n');
            continue;
        }
        if trimmed.parse::<u32>().is_ok() {
            continue;
        }
        if drop_lines.contains(trimmed) {
            continue;
        }
        push_line_without_nulls(&mut out, line);
        out.push('\n');
    }
    out
}

fn push_line_without_nulls(out: &mut String, line: &str) {
    if line.contains('\0') {
        for ch in line.chars() {
            if ch != '\0' {
                out.push(ch);
            }
        }
    } else {
        out.push_str(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"# Title

Intro paragraph here.

## Methods

We recruited participants from a local university and gave them tasks.
The protocol was approved by our IRB.

## Results

Performance improved by 12% on average across all three conditions
of the experiment. Participants reported moderate fatigue.

## References

1. Foo et al.
2. Bar et al.
"#;

    #[test]
    fn splits_headings_and_drops_references() {
        let map = build_from_str(SAMPLE, &[]);
        assert_eq!(map.source, TocSource::MarkdownHeadings);
        let titles: Vec<&str> = map.sections.iter().map(|s| s.title.as_str()).collect();
        assert!(titles.contains(&"Title"));
        assert!(titles.contains(&"Methods"));
        assert!(titles.contains(&"Results"));
        assert!(!titles.contains(&"References"), "References must be filtered");
    }

    #[test]
    fn slug_ids_and_offsets_resolve_to_original() {
        let map = build_from_str(SAMPLE, &[]);
        let methods = map.sections.iter().find(|s| s.title == "Methods").unwrap();
        assert_eq!(methods.id, "methods");
        let start = methods.byte_offset as usize;
        let end = start + methods.byte_len as usize;
        let body = &SAMPLE[start..end];
        assert!(body.contains("participants"));
        assert!(methods.word_count > 5);
    }

    #[test]
    fn no_headings_chunks_with_offsets() {
        let plain = "word ".repeat(2500);
        let map = build_from_str(&plain, &[]);
        assert_eq!(map.source, TocSource::Chunked);
        assert!(map.sections.len() >= 3);
        assert!(map.sections[0].id.starts_with("part-"));
        for s in &map.sections {
            assert!(s.byte_len > 0);
            assert!((s.byte_offset + s.byte_len) as usize <= plain.len());
        }
    }

    #[test]
    fn bookmarks_hint_sets_source() {
        let hint = vec![TocEntry {
            id: "methods".into(),
            title: "Methods".into(),
            level: 1,
            word_estimate: 0,
            start_page: None,
            end_page: None,
        }];
        let map = build_from_str(SAMPLE, &hint);
        assert_eq!(map.source, TocSource::PdfBookmarks);
    }

    #[test]
    fn duplicate_titles_get_unique_ids() {
        let md = "## Notes\n\nA.\n\n## Notes\n\nB.\n";
        let map = build_from_str(md, &[]);
        let ids: Vec<&str> = map.sections.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["notes", "notes-2"]);
    }

    #[test]
    fn long_sections_split_into_labelled_chunks() {
        let mut md = String::from("## Methods\n\n");
        md.push_str(&"word ".repeat(3500));
        md.push_str("\n## Results\n\nShort.\n");
        let map = build_from_str(&md, &[]);
        let titles: Vec<&str> = map.sections.iter().map(|s| s.title.as_str()).collect();
        assert!(titles.iter().any(|t| t.contains("Methods (1/2)")));
        assert!(titles.iter().any(|t| t.contains("Methods (2/2)")));
        let methods_chunks: Vec<&SectionIndex> = map
            .sections
            .iter()
            .filter(|s| s.title.starts_with("Methods"))
            .collect();
        assert_eq!(methods_chunks.len(), 2);
        for s in &methods_chunks {
            assert!(s.word_count as usize <= SECTION_SPLIT_THRESHOLD);
            // Each chunk's slice must lie within the source string.
            let end = (s.byte_offset + s.byte_len) as usize;
            assert!(end <= md.len());
        }
    }

    #[test]
    fn clean_markdown_drops_page_numbers() {
        let mut md = String::new();
        md.push_str("Real content here.\n");
        md.push_str("42\n");
        md.push_str("More content.\n");
        let cleaned = clean_markdown(&md);
        assert!(!cleaned.lines().any(|l| l.trim() == "42"));
        assert!(cleaned.contains("Real content here."));
    }

    #[test]
    fn tracks_pages_across_sentinels() {
        let md = "# Title\n\nIntro on page 1.\n\n<!--ZMCP_PAGE:2-->\n\n## Methods\n\nMethods on page 2.\nMore on page 2.\n\n<!--ZMCP_PAGE:3-->\n\nMore methods on page 3.\n\n## Results\n\n<!--ZMCP_PAGE:4-->\n\nResults on page 4.\n";
        let map = build_from_str(md, &[]);
        let title = map.sections.iter().find(|s| s.title == "Title").unwrap();
        assert_eq!(title.start_page, Some(1));
        assert!(matches!(title.end_page, Some(1) | Some(2)));
        let methods = map.sections.iter().find(|s| s.title == "Methods").unwrap();
        assert_eq!(methods.start_page, Some(2));
        assert_eq!(methods.end_page, Some(3));
        let results = map.sections.iter().find(|s| s.title == "Results").unwrap();
        assert_eq!(results.start_page, Some(4));
        assert_eq!(results.end_page, Some(4));
    }

    #[test]
    fn page_at_returns_none_when_no_marks() {
        assert_eq!(page_at(0, &[]), None);
        assert_eq!(page_at(999, &[]), None);
    }

    #[test]
    fn extract_page_marks_finds_all() {
        let md = "alpha\n<!--ZMCP_PAGE:2-->\nbeta\n<!--ZMCP_PAGE:7-->\ngamma\n";
        let marks = extract_page_marks(md);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].1, 2);
        assert_eq!(marks[1].1, 7);
        assert!(marks[0].0 < marks[1].0);
    }

    #[test]
    fn clean_markdown_preserves_page_sentinels() {
        // Cheap path
        let md = "Real.\n<!--ZMCP_PAGE:5-->\nMore.\n";
        let cleaned = clean_markdown(md);
        assert!(cleaned.contains("<!--ZMCP_PAGE:5-->"));

        // Heavy path: build a doc above the size threshold.
        let mut big = String::new();
        big.push_str("<!--ZMCP_PAGE:1-->\n");
        for i in 0..(CLEAN_HEURISTIC_MIN_LINES + 10) {
            big.push_str(&format!("Body line {i} unique.\n"));
        }
        big.push_str("<!--ZMCP_PAGE:2-->\n");
        let cleaned = clean_markdown(&big);
        assert!(cleaned.contains("<!--ZMCP_PAGE:1-->"));
        assert!(cleaned.contains("<!--ZMCP_PAGE:2-->"));
    }

    #[test]
    fn clean_markdown_drops_repeats_only_on_large_docs() {
        // Small doc: repeats are preserved (cheap path).
        let mut md = String::new();
        for _ in 0..5 { md.push_str("Journal of Foo\n"); }
        md.push_str("Real.\n");
        let cleaned = clean_markdown(&md);
        assert!(cleaned.contains("Journal of Foo"));

        // Large doc: repeats are dropped (heavy path). Body lines must
        // be unique or the heuristic will drop them too.
        let mut big = String::new();
        for _ in 0..5 { big.push_str("Journal of Bar\n"); }
        for i in 0..(CLEAN_HEURISTIC_MIN_LINES + 10) {
            big.push_str(&format!("Body line {i} with some unique content.\n"));
        }
        let cleaned = clean_markdown(&big);
        assert!(!cleaned.contains("Journal of Bar"));
        assert!(cleaned.contains("Body line 5 with some unique content."));
    }
}
