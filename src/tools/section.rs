//! get_section MCP tool. Reads exactly one section out of the cached
//! `.md` file via byte offsets — never loads the whole map content
//! into RAM. Page sentinels in the slice are rewritten to clickable
//! `zotero://` citation links before the JSON response is returned.

use std::sync::{Arc, OnceLock};

use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::item::resolve_pdf_and_attachment_key;
use crate::db::search::{item_id_for_key, scalar_field};
use crate::pdf::{cache, SectionIndex, SectionIndexMap};
use crate::tools::toc::{resolve_section_map, ResolveError};
use crate::tools::AppState;

pub const DEFAULT_MAX_WORDS: u32 = 2000;
pub const HARD_MAX_WORDS: u32 = 4000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SectionInput {
    pub key: String,
    pub section_id: String,
    #[serde(default)]
    pub max_words: Option<u32>,
}

fn sentinel_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<!--ZMCP_PAGE:(\d+)-->").expect("sentinel regex"))
}

/// Render a single `cite_link_template` with the given attachment key
/// and page number. Replaces both `{attachment_key}` and `{page}`.
fn render_cite_link(template: &str, attachment_key: &str, page: u32) -> String {
    template
        .replace("{attachment_key}", attachment_key)
        .replace("{page}", &page.to_string())
}

/// Rewrite every `<!--ZMCP_PAGE:N-->` sentinel in `raw` to a clickable
/// markdown link of the form `[p.N](<cite_link>)`. Returns the rewritten
/// body. When no sentinels are present, returns `raw` unchanged.
fn inject_citation_links(raw: &str, attachment_key: &str, template: &str) -> String {
    sentinel_re()
        .replace_all(raw, |caps: &regex::Captures<'_>| {
            let page: u32 = caps[1].parse().unwrap_or(0);
            let url = render_cite_link(template, attachment_key, page);
            format!("[p.{page}]({url})")
        })
        .into_owned()
}

pub fn handle(state: &Arc<AppState>, input: SectionInput) -> Value {
    let max_words = input
        .max_words
        .unwrap_or(DEFAULT_MAX_WORDS)
        .min(HARD_MAX_WORDS);

    let conn = state.conn.lock().expect("db mutex poisoned");
    let _title = item_id_for_key(&conn, &input.key)
        .ok()
        .flatten()
        .and_then(|id| scalar_field(&conn, id, "title").ok().flatten());

    let (pdf, attachment_key) = match resolve_pdf_and_attachment_key(&conn, &state.config, &input.key) {
        Ok(Some(pair)) => pair,
        Ok(None) => return json!({"error": format!("no PDF for {}", input.key)}),
        Err(e) => return json!({"error": e.to_string()}),
    };
    drop(conn);

    let template = state.config.cite_link_template.clone();

    // Fast path: if the on-disk index already has content (md_relpath
    // set) and the requested section exists, slice-read it without
    // touching lopdf or the converter.
    if let Some(map) = cache::load_index(&pdf) {
        if !map.is_structural_only() {
            if let Some(idx) = map.sections.iter().find(|s| s.id == input.section_id) {
                return read_and_respond(&pdf, &map, idx, max_words, &input, &attachment_key, &template);
            }
        }
    }

    // Cold path: build (or rebuild from structural-only) the index via
    // the converter, then slice-read.
    let map = match resolve_section_map(&pdf, state.config.converter, &state.conversion_lock) {
        Ok(m) => m,
        Err(ResolveError::Encrypted) => return json!({"error": "PDF is encrypted"}),
        Err(ResolveError::NoConverter) => {
            return json!({"error": "no converter configured; cannot extract sections"});
        }
        Err(ResolveError::Other(msg)) => return json!({"error": msg}),
    };

    let Some(idx) = map.sections.iter().find(|s| s.id == input.section_id) else {
        return json!({
            "error": format!("section_id '{}' not found", input.section_id),
            "available_ids": map.sections.iter().map(|s| &s.id).collect::<Vec<_>>(),
        });
    };
    read_and_respond(&pdf, &map, idx, max_words, &input, &attachment_key, &template)
}

#[allow(clippy::too_many_arguments)]
fn read_and_respond(
    pdf: &std::path::Path,
    map: &SectionIndexMap,
    idx: &SectionIndex,
    max_words: u32,
    input: &SectionInput,
    attachment_key: &str,
    cite_link_template: &str,
) -> Value {
    let raw = match cache::read_section(pdf, map, idx) {
        Ok(s) => s,
        Err(e) => return json!({"error": e.to_string()}),
    };

    let (truncated, word_count) = truncate_to_max_words(&raw, idx.word_count, max_words);
    let content = inject_citation_links(&truncated, attachment_key, cite_link_template);

    // `cite_link` is the resolved URL for the section's start_page so
    // the caller can render a single "open in Zotero" button without
    // re-applying the template. `None` when no page data is known.
    let cite_link = idx
        .start_page
        .map(|p| render_cite_link(cite_link_template, attachment_key, p));

    // Pre-built clickable markdown the model can paste verbatim into
    // chat. Form: `[<Title> (p.N)](<url>)` or `[<Title> (p.N–M)](<url>)`
    // for multi-page sections. Only emitted when a page is known.
    let cite_markdown = cite_link.as_ref().map(|url| {
        let page_part = match (idx.start_page, idx.end_page) {
            (Some(s), Some(e)) if e > s => format!("p.{s}–{e}"),
            (Some(s), _) => format!("p.{s}"),
            _ => String::new(),
        };
        if page_part.is_empty() {
            format!("[{}]({})", idx.title, url)
        } else {
            format!("[{} ({})]({})", idx.title, page_part, url)
        }
    });

    // Compact inline footnote the model is instructed to append after
    // every factual sentence drawn from this section. Form:
    // `[p.N](<url>)`. Empty when no page is known.
    let inline_footnote = cite_link
        .as_ref()
        .zip(idx.start_page)
        .map(|(url, p)| format!("[p.{p}]({url})"));

    let mut out = json!({
        "key": input.key,
        "section_id": idx.id,
        "title": idx.title,
        "content": content,
        "word_count": word_count,
        "total_sections": map.sections.len(),
        "attachment_key": attachment_key,
    });
    if let Some(p) = idx.start_page {
        out["start_page"] = json!(p);
    }
    if let Some(p) = idx.end_page {
        out["end_page"] = json!(p);
    }
    if let Some(link) = cite_link {
        out["cite_link"] = json!(link);
    }
    if let Some(md) = cite_markdown {
        out["cite_markdown"] = json!(md);
    }
    if let Some(fn_) = inline_footnote {
        out["inline_footnote"] = json!(fn_);
    }
    out
}

/// Single-pass nth-whitespace truncation. Returns the original `String`
/// (taking ownership) when no truncation is needed, otherwise an owned
/// truncated copy with a note appended. Avoids the prior pattern of
/// `split_whitespace().collect::<Vec<&str>>().join(" ")`.
fn truncate_to_max_words(raw: &str, known_count: u32, max_words: u32) -> (String, u32) {
    if known_count <= max_words {
        return (raw.to_string(), known_count);
    }
    // Walk bytes; find the end of the `max_words`-th word. Safe for
    // UTF-8 because we cut on ASCII whitespace only.
    let mut words_seen = 0u32;
    let mut in_word = false;
    let mut cut_at = raw.len();
    for (i, b) in raw.bytes().enumerate() {
        let ws = matches!(b, b' ' | b'\t' | b'\n' | b'\r');
        if !ws {
            if !in_word {
                in_word = true;
            }
        } else if in_word {
            in_word = false;
            words_seen += 1;
            if words_seen >= max_words {
                cut_at = i;
                break;
            }
        }
    }
    if in_word && words_seen < max_words {
        words_seen += 1;
    }
    let mut out = String::with_capacity(cut_at + 128);
    out.push_str(&raw[..cut_at]);
    out.push_str(&format!(
        "\n\n[Truncated at {max_words} words. Call get_section again with the same section_id — this section continues.]"
    ));
    (out, words_seen.min(max_words))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_short_returns_full() {
        let (out, n) = truncate_to_max_words("hello world", 2, 100);
        assert_eq!(out, "hello world");
        assert_eq!(n, 2);
    }

    #[test]
    fn truncate_long_cuts_at_word_boundary() {
        let text = "a b c d e f g h i j";
        let (out, n) = truncate_to_max_words(text, 10, 4);
        assert!(out.starts_with("a b c d"));
        assert!(out.contains("Truncated at 4 words"));
        assert_eq!(n, 4);
    }

    #[test]
    fn injects_zotero_anchors() {
        let body = "intro\n<!--ZMCP_PAGE:2-->\nmethods\n<!--ZMCP_PAGE:3-->\nresults\n";
        let out = inject_citation_links(
            body,
            "ABCD1234",
            crate::config::DEFAULT_CITE_LINK_TEMPLATE,
        );
        assert!(out.contains("[p.2](zotero://open-pdf/library/items/ABCD1234?page=2)"));
        assert!(out.contains("[p.3](zotero://open-pdf/library/items/ABCD1234?page=3)"));
        assert!(!out.contains("<!--ZMCP_PAGE:"));
    }

    #[test]
    fn no_sentinels_no_changes() {
        let body = "plain markdown body with no markers";
        let out = inject_citation_links(body, "X", "https://example.com/{attachment_key}/{page}");
        assert_eq!(out, body);
    }

    #[test]
    fn render_link_substitutes_both_placeholders() {
        let link = render_cite_link("zot://{attachment_key}#{page}", "KEY", 12);
        assert_eq!(link, "zot://KEY#12");
    }
}
