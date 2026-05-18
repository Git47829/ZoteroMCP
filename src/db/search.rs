//! Library search: title + abstract LIKE with optional filters.

use std::collections::HashMap;

use regex::Regex;
use rusqlite::{Connection, ToSql};
use serde::Serialize;

use crate::db::TypeIds;
use crate::error::Result;

pub const MAX_RESULTS_CAP: usize = 50;
pub const DEFAULT_RESULTS: usize = 10;

#[derive(Debug, Clone, Serialize)]
pub struct ItemStub {
    pub key: String,
    pub title: String,
    pub authors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    pub item_type: String,
    pub tags: Vec<String>,
    pub has_pdf: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn search_items(
    conn: &Connection,
    type_ids: &TypeIds,
    query: &str,
    author: Option<&str>,
    year: Option<i32>,
    tag: Option<&str>,
    collection_key: Option<&str>,
    max_results: usize,
) -> Result<Vec<ItemStub>> {
    let limit = max_results.clamp(1, MAX_RESULTS_CAP) as i64;
    let pattern = format!("%{}%", query.trim());

    // Build SQL. Mandatory clauses + optional filters joined via EXISTS.
    let mut sql = String::from(
        r#"
        SELECT DISTINCT i.itemID, i.key, it.typeName
        FROM items i
        JOIN itemTypes it ON it.itemTypeID = i.itemTypeID
        LEFT JOIN itemData       dt ON dt.itemID = i.itemID
            AND dt.fieldID = (SELECT fieldID FROM fields WHERE fieldName = 'title')
        LEFT JOIN itemDataValues vt ON vt.valueID = dt.valueID
        LEFT JOIN itemData       da ON da.itemID = i.itemID
            AND da.fieldID = (SELECT fieldID FROM fields WHERE fieldName = 'abstractNote')
        LEFT JOIN itemDataValues va ON va.valueID = da.valueID
        WHERE i.itemTypeID NOT IN (?, ?, ?)
          AND i.itemID NOT IN (SELECT itemID FROM itemAttachments WHERE parentItemID IS NOT NULL)
          AND i.itemID NOT IN (SELECT itemID FROM itemNotes       WHERE parentItemID IS NOT NULL)
          AND i.itemID NOT IN (SELECT itemID FROM deletedItems)
        "#,
    );
    let mut params: Vec<Box<dyn ToSql>> = vec![
        Box::new(type_ids.note),
        Box::new(type_ids.attachment),
        Box::new(type_ids.annotation),
    ];

    if !pattern.trim_matches('%').is_empty() {
        sql.push_str(" AND (vt.value LIKE ? OR va.value LIKE ?) ");
        params.push(Box::new(pattern.clone()));
        params.push(Box::new(pattern));
    }

    if let Some(a) = author {
        sql.push_str(
            r#" AND EXISTS (
                SELECT 1 FROM itemCreators ic
                JOIN creators c ON c.creatorID = ic.creatorID
                WHERE ic.itemID = i.itemID
                  AND (c.lastName LIKE ? OR c.firstName LIKE ?)
            ) "#,
        );
        let pat = format!("%{a}%");
        params.push(Box::new(pat.clone()));
        params.push(Box::new(pat));
    }

    if let Some(y) = year {
        sql.push_str(
            r#" AND EXISTS (
                SELECT 1 FROM itemData id2
                JOIN itemDataValues idv ON idv.valueID = id2.valueID
                WHERE id2.itemID = i.itemID
                  AND id2.fieldID = (SELECT fieldID FROM fields WHERE fieldName = 'date')
                  AND idv.value LIKE ?
            ) "#,
        );
        params.push(Box::new(format!("%{y}%")));
    }

    if let Some(t) = tag {
        sql.push_str(
            r#" AND EXISTS (
                SELECT 1 FROM itemTags it2
                JOIN tags tg ON tg.tagID = it2.tagID
                WHERE it2.itemID = i.itemID AND tg.name = ?
            ) "#,
        );
        params.push(Box::new(t.to_string()));
    }

    if let Some(ck) = collection_key {
        sql.push_str(
            r#" AND EXISTS (
                SELECT 1 FROM collectionItems ci
                JOIN collections co ON co.collectionID = ci.collectionID
                WHERE ci.itemID = i.itemID AND co.key = ?
            ) "#,
        );
        params.push(Box::new(ck.to_string()));
    }

    sql.push_str(" ORDER BY i.dateAdded DESC LIMIT ? ");
    params.push(Box::new(limit));

    let mut stmt = conn.prepare(&sql)?;
    let param_refs: Vec<&dyn ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(param_refs.as_slice(), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;

    let mut stubs = Vec::new();
    let year_re = Regex::new(r"\b(\d{4})\b").unwrap();
    for row in rows {
        let (item_id, key, item_type) = row?;
        stubs.push(build_stub(conn, item_id, key, item_type, &year_re)?);
    }
    Ok(stubs)
}

fn build_stub(
    conn: &Connection,
    item_id: i64,
    key: String,
    item_type: String,
    year_re: &Regex,
) -> Result<ItemStub> {
    let title = scalar_field(conn, item_id, "title")?.unwrap_or_default();
    let year = scalar_field(conn, item_id, "date")?
        .as_deref()
        .and_then(|d| year_re.captures(d))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok());

    let authors = load_authors(conn, item_id)?;
    let tags = load_tags(conn, item_id)?;
    let has_pdf = conn.query_row(
        "SELECT 1 FROM itemAttachments WHERE parentItemID = ? AND contentType = 'application/pdf' LIMIT 1",
        [item_id],
        |_| Ok(()),
    ).is_ok();

    Ok(ItemStub { key, title, authors, year, item_type, tags, has_pdf })
}

pub(crate) fn scalar_field(
    conn: &Connection,
    item_id: i64,
    field_name: &str,
) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached(
        r#"
        SELECT idv.value FROM itemData id
        JOIN itemDataValues idv ON idv.valueID = id.valueID
        JOIN fields f ON f.fieldID = id.fieldID
        WHERE id.itemID = ? AND f.fieldName = ?
        "#,
    )?;
    let val = stmt
        .query_row(rusqlite::params![item_id, field_name], |r| r.get::<_, String>(0))
        .ok();
    Ok(val)
}

pub(crate) fn load_authors(conn: &Connection, item_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        r#"
        SELECT c.firstName, c.lastName FROM itemCreators ic
        JOIN creators c ON c.creatorID = ic.creatorID
        WHERE ic.itemID = ?
        ORDER BY ic.orderIndex ASC
        "#,
    )?;
    let rows = stmt.query_map([item_id], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (first, last) = row?;
        let first = first.unwrap_or_default();
        let last = last.unwrap_or_default();
        if first.is_empty() {
            if !last.is_empty() {
                out.push(last);
            }
        } else {
            out.push(format!("{last}, {first}"));
        }
    }
    Ok(out)
}

pub(crate) fn load_tags(conn: &Connection, item_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT t.name FROM itemTags it JOIN tags t ON t.tagID = it.tagID WHERE it.itemID = ? ORDER BY t.name",
    )?;
    let rows = stmt.query_map([item_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// One-shot lookup: itemID by 8-char key.
pub(crate) fn item_id_for_key(conn: &Connection, key: &str) -> Result<Option<i64>> {
    let id = conn
        .query_row("SELECT itemID FROM items WHERE key = ?", [key], |r| r.get::<_, i64>(0))
        .ok();
    Ok(id)
}

/// Map of fieldName → fieldID. Cached at startup if needed; cheap enough to
/// rebuild per-query for now (Zotero `fields` table is < 200 rows).
#[allow(dead_code)]
pub(crate) fn field_map(conn: &Connection) -> Result<HashMap<String, i64>> {
    let mut stmt = conn.prepare("SELECT fieldName, fieldID FROM fields")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut map = HashMap::new();
    for row in rows {
        let (n, i) = row?;
        map.insert(n, i);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    fn setup() -> (rusqlite::Connection, TypeIds) {
        let conn = test_db::fresh();
        let type_ids = TypeIds::load(&conn).unwrap();
        (conn, type_ids)
    }

    #[test]
    fn returns_top_level_papers_only() {
        let (conn, tids) = setup();
        let results = search_items(&conn, &tids, "", None, None, None, None, 50).unwrap();
        let keys: Vec<_> = results.iter().map(|s| s.key.as_str()).collect();
        assert!(keys.contains(&"PAPER001A"));
        assert!(keys.contains(&"PAPER002B"));
        assert!(!keys.contains(&"ATTACH001"), "attachments must be filtered");
        assert!(!keys.contains(&"NOTE0001A"), "notes must be filtered");
        assert!(!keys.contains(&"TRASHED01"), "trashed items must be filtered");
    }

    #[test]
    fn query_matches_title_and_abstract() {
        let (conn, tids) = setup();
        let by_title = search_items(&conn, &tids, "Attention", None, None, None, None, 10).unwrap();
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].key, "PAPER001A");
        assert_eq!(by_title[0].year, Some(2017));
        assert!(by_title[0].has_pdf);

        let by_abs = search_items(&conn, &tids, "landmark", None, None, None, None, 10).unwrap();
        assert_eq!(by_abs.len(), 1);
        assert_eq!(by_abs[0].key, "PAPER001A");
    }

    #[test]
    fn author_filter_works() {
        let (conn, tids) = setup();
        let r = search_items(&conn, &tids, "", Some("Vaswani"), None, None, None, 10).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].authors, vec!["Vaswani, Ashish", "Shazeer, Noam"]);
    }

    #[test]
    fn collection_filter_works() {
        let (conn, tids) = setup();
        let r = search_items(&conn, &tids, "", None, None, None, Some("COLLA001"), 10).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].key, "PAPER001A");
    }

    #[test]
    fn max_results_capped() {
        let (conn, tids) = setup();
        let r = search_items(&conn, &tids, "", None, None, None, None, 10_000).unwrap();
        assert!(r.len() <= MAX_RESULTS_CAP);
    }

    #[test]
    fn year_filter_works() {
        let (conn, tids) = setup();
        let r = search_items(&conn, &tids, "", None, Some(2017), None, None, 10).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].key, "PAPER001A");
    }
}
