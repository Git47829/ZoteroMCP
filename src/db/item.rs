//! Single-item metadata lookup.

use std::path::PathBuf;

use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;

use crate::config::Config;
use crate::db::search::{item_id_for_key, load_authors, load_tags, scalar_field};
use crate::error::{Result, ZoteroError};

#[derive(Debug, Clone, Serialize)]
pub struct ItemDetail {
    pub key: String,
    pub title: String,
    pub authors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    pub item_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstract_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
    pub tags: Vec<String>,
    pub collections: Vec<String>,
    pub date_added: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdf_path: Option<String>,
}

pub fn get_item(
    conn: &Connection,
    config: &Config,
    key: &str,
    fields: Option<&[&str]>,
) -> Result<Option<ItemDetail>> {
    let Some(item_id) = item_id_for_key(conn, key)? else {
        return Ok(None);
    };

    let (item_type, date_added): (String, String) = conn
        .query_row(
            "SELECT it.typeName, i.dateAdded FROM items i \
             JOIN itemTypes it ON it.itemTypeID = i.itemTypeID WHERE i.itemID = ?",
            [item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                ZoteroError::NotFound { key: key.to_string() }
            }
            other => other.into(),
        })?;

    let year_re = Regex::new(r"\b(\d{4})\b").unwrap();
    let date_str = scalar_field(conn, item_id, "date")?;
    let year = date_str
        .as_deref()
        .and_then(|d| year_re.captures(d))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok());

    let want = |name: &str| fields.is_none_or(|set| set.iter().any(|f| f.eq_ignore_ascii_case(name)));

    let mut detail = ItemDetail {
        key: key.to_string(),
        title: scalar_field(conn, item_id, "title")?.unwrap_or_default(),
        authors: load_authors(conn, item_id)?,
        year,
        item_type,
        abstract_note: None,
        doi: None,
        url: None,
        publication: None,
        volume: None,
        issue: None,
        pages: None,
        tags: load_tags(conn, item_id)?,
        collections: load_collection_names(conn, item_id)?,
        date_added,
        pdf_path: None,
    };

    if want("abstract") || want("abstract_note") || want("abstractNote") {
        detail.abstract_note = scalar_field(conn, item_id, "abstractNote")?;
    }
    if want("doi") {
        detail.doi = scalar_field(conn, item_id, "DOI")?;
    }
    if want("url") {
        detail.url = scalar_field(conn, item_id, "url")?;
    }
    if want("publication") || want("publicationTitle") {
        detail.publication = scalar_field(conn, item_id, "publicationTitle")?;
    }
    if want("volume") {
        detail.volume = scalar_field(conn, item_id, "volume")?;
    }
    if want("issue") {
        detail.issue = scalar_field(conn, item_id, "issue")?;
    }
    if want("pages") {
        detail.pages = scalar_field(conn, item_id, "pages")?;
    }
    if want("pdf_path") || want("pdfPath") || fields.is_none() {
        detail.pdf_path = resolve_pdf_path(conn, config, key)?
            .map(|p| p.to_string_lossy().into_owned());
    }

    Ok(Some(detail))
}

fn load_collection_names(conn: &Connection, item_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT co.collectionName FROM collectionItems ci \
         JOIN collections co ON co.collectionID = ci.collectionID \
         WHERE ci.itemID = ? ORDER BY co.collectionName",
    )?;
    let rows = stmt.query_map([item_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Resolve the absolute filesystem path of the first PDF attachment of
/// `parent_key` together with the 8-char Zotero attachment key. Returns
/// `None` when no attachment exists, the path field is empty, or the
/// file is missing on disk.
pub fn resolve_pdf_and_attachment_key(
    conn: &Connection,
    config: &Config,
    parent_key: &str,
) -> Result<Option<(PathBuf, String)>> {
    let Some(parent_id) = item_id_for_key(conn, parent_key)? else {
        return Ok(None);
    };

    let row: Option<(String, String)> = conn
        .query_row(
            r#"SELECT ai.key, a.path FROM itemAttachments a
               JOIN items ai ON ai.itemID = a.itemID
               WHERE a.parentItemID = ? AND a.contentType = 'application/pdf'
               ORDER BY ai.dateAdded LIMIT 1"#,
            [parent_id],
            |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())),
        )
        .ok();
    let Some((att_key, path)) = row else {
        return Ok(None);
    };
    if path.is_empty() {
        return Ok(None);
    }

    // Path is `storage:filename.pdf` for managed files, or an absolute /
    // relative filesystem path for linked files.
    let candidate = if let Some(rest) = path.strip_prefix("storage:") {
        config.storage_dir.join(&att_key).join(rest)
    } else {
        PathBuf::from(&path)
    };

    if candidate.exists() {
        Ok(Some((candidate, att_key)))
    } else {
        Ok(None)
    }
}

/// Convenience wrapper for callers that only need the path. Prefer
/// [`resolve_pdf_and_attachment_key`] when the attachment key is needed
/// to build a citation link.
pub fn resolve_pdf_path(
    conn: &Connection,
    config: &Config,
    parent_key: &str,
) -> Result<Option<PathBuf>> {
    Ok(resolve_pdf_and_attachment_key(conn, config, parent_key)?.map(|(p, _)| p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Converter};
    use crate::db::test_db;

    fn cfg() -> Config {
        Config {
            db_path: PathBuf::from("/tmp/none.sqlite"),
            storage_dir: PathBuf::from("/tmp/zotero-mcp-test-storage"),
            cache_dir: PathBuf::from("/tmp/zotero-mcp-test-storage"),
            converter: Converter::None,
            cite_link_template: crate::config::DEFAULT_CITE_LINK_TEMPLATE.to_string(),
        }
    }

    #[test]
    fn returns_full_metadata_for_known_item() {
        let conn = test_db::fresh();
        let item = get_item(&conn, &cfg(), "PAPER001A", None).unwrap().unwrap();
        assert_eq!(item.title, "Attention Is All You Need");
        assert_eq!(item.year, Some(2017));
        assert_eq!(item.item_type, "journalArticle");
        assert_eq!(item.publication.as_deref(), Some("NeurIPS"));
        assert_eq!(item.doi.as_deref(), Some("10.1234/abc"));
        assert_eq!(item.collections, vec!["ML Papers".to_string()]);
        assert_eq!(item.tags, vec!["ml".to_string(), "transformers".to_string()]);
        assert!(item.pdf_path.is_none(), "no real file on disk in test");
    }

    #[test]
    fn missing_key_returns_none() {
        let conn = test_db::fresh();
        let got = get_item(&conn, &cfg(), "ZZZZZZZZ", None).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn field_subset_omits_others() {
        let conn = test_db::fresh();
        let item = get_item(&conn, &cfg(), "PAPER001A", Some(&["title"])).unwrap().unwrap();
        assert_eq!(item.title, "Attention Is All You Need");
        assert!(item.doi.is_none());
        assert!(item.abstract_note.is_none());
        assert!(item.publication.is_none());
    }
}
