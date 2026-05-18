//! Child-note retrieval (HTML stripped to plain text).

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;

use crate::db::search::item_id_for_key;
use crate::error::Result;

#[derive(Debug, Clone, Serialize)]
pub struct Note {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub content: String,
    pub date_modified: String,
}

pub fn get_notes(conn: &Connection, parent_key: &str) -> Result<Vec<Note>> {
    let Some(parent_id) = item_id_for_key(conn, parent_key)? else {
        return Ok(vec![]);
    };

    let mut stmt = conn.prepare(
        r#"
        SELECT i.key, n.title, n.note, i.dateModified
        FROM itemNotes n
        JOIN items i ON i.itemID = n.itemID
        WHERE n.parentItemID = ?
          AND i.itemID NOT IN (SELECT itemID FROM deletedItems)
        ORDER BY i.dateModified DESC
        "#,
    )?;
    let rows = stmt.query_map([parent_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, String>(3)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (key, title, html, date_modified) = row?;
        out.push(Note {
            key,
            title: title.filter(|s| !s.is_empty()),
            content: strip_html(&html),
            date_modified,
        });
    }
    Ok(out)
}

/// Cheap HTML-to-text pass: drop tags + decode a handful of entities.
/// Zotero serializes notes itself, so its output is well-formed enough for
/// this approach to be reliable without dragging in a full parser.
pub fn strip_html(input: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());

    let no_tags = tag_re.replace_all(input, "");
    let mut out = String::with_capacity(no_tags.len());
    let mut chars = no_tags.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        // Read up to the next `;` (max 8 chars to bound work).
        let mut entity = String::new();
        for _ in 0..8 {
            match chars.peek() {
                Some(';') => {
                    chars.next();
                    break;
                }
                Some(_) => entity.push(chars.next().unwrap()),
                None => break,
            }
        }
        let replacement = match entity.as_str() {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" | "#39" => "'",
            "nbsp" | "#160" => " ",
            _ => "",
        };
        if replacement.is_empty() && !entity.is_empty() {
            // Unknown entity — drop it.
            continue;
        }
        out.push_str(replacement);
    }

    // Collapse runs of whitespace to single spaces and trim.
    static WS_RE: OnceLock<Regex> = OnceLock::new();
    let ws_re = WS_RE.get_or_init(|| Regex::new(r"\s+").unwrap());
    ws_re.replace_all(out.trim(), " ").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    #[test]
    fn returns_notes_for_parent() {
        let conn = test_db::fresh();
        let notes = get_notes(&conn, "PAPER001A").unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "NOTE0001A");
        assert_eq!(notes[0].title.as_deref(), Some("My note"));
        assert_eq!(notes[0].content, "Great paper!");
    }

    #[test]
    fn unknown_parent_yields_empty() {
        let conn = test_db::fresh();
        assert!(get_notes(&conn, "ZZZZZZZZ").unwrap().is_empty());
    }

    #[test]
    fn strip_html_decodes_basic_entities() {
        assert_eq!(strip_html("<p>Hello&nbsp;<b>world</b>!</p>"), "Hello world!");
        assert_eq!(strip_html("a &amp; b &lt; c"), "a & b < c");
        assert_eq!(strip_html("&quot;quoted&quot;"), "\"quoted\"");
    }

    #[test]
    fn strip_html_collapses_whitespace() {
        assert_eq!(strip_html("<p>line1</p>\n\n<p>line2</p>"), "line1 line2");
    }
}
