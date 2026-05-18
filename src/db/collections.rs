//! Flat list of collections with parent keys + item counts.

use rusqlite::Connection;
use serde::Serialize;

use crate::db::TypeIds;
use crate::error::Result;

#[derive(Debug, Clone, Serialize)]
pub struct CollectionNode {
    pub key: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    pub item_count: usize,
}

pub fn list_collections(conn: &Connection, type_ids: &TypeIds) -> Result<Vec<CollectionNode>> {
    // Real Zotero ships a `deletedCollections` table; older / minimal test
    // schemas don't. Probe sqlite_master once and pick the right SQL.
    let has_deleted: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='deletedCollections'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    let sql = if has_deleted {
        r#"SELECT collectionID, key, collectionName, parentCollectionID
           FROM collections
           WHERE collectionID NOT IN (SELECT collectionID FROM deletedCollections)
           ORDER BY collectionName"#
    } else {
        r#"SELECT collectionID, key, collectionName, parentCollectionID
           FROM collections
           ORDER BY collectionName"#
    };
    let mut stmt = conn.prepare(sql)?;

    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;

    // Build (id → key) map for resolving parent_key.
    let raw: Vec<(i64, String, String, Option<i64>)> =
        rows.collect::<std::result::Result<Vec<_>, _>>()?;
    let id_to_key: std::collections::HashMap<i64, String> =
        raw.iter().map(|(id, k, _, _)| (*id, k.clone())).collect();

    let mut out = Vec::with_capacity(raw.len());
    for (id, key, name, parent_id) in raw {
        let item_count = top_level_item_count(conn, type_ids, id)?;
        out.push(CollectionNode {
            key,
            name,
            parent_key: parent_id.and_then(|p| id_to_key.get(&p).cloned()),
            item_count,
        });
    }
    Ok(out)
}

fn top_level_item_count(conn: &Connection, type_ids: &TypeIds, coll_id: i64) -> Result<usize> {
    let n: i64 = conn.query_row(
        r#"
        SELECT COUNT(*) FROM collectionItems ci
        JOIN items i ON i.itemID = ci.itemID
        WHERE ci.collectionID = ?
          AND i.itemTypeID NOT IN (?, ?, ?)
          AND i.itemID NOT IN (SELECT itemID FROM itemAttachments WHERE parentItemID IS NOT NULL)
          AND i.itemID NOT IN (SELECT itemID FROM itemNotes       WHERE parentItemID IS NOT NULL)
          AND i.itemID NOT IN (SELECT itemID FROM deletedItems)
        "#,
        rusqlite::params![coll_id, type_ids.note, type_ids.attachment, type_ids.annotation],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    #[test]
    fn lists_with_counts() {
        let conn = test_db::fresh();
        let tids = TypeIds::load(&conn).unwrap();
        let cols = list_collections(&conn, &tids).unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].key, "COLLA001");
        assert_eq!(cols[0].name, "ML Papers");
        assert_eq!(cols[0].item_count, 1);
        assert!(cols[0].parent_key.is_none());
    }
}
