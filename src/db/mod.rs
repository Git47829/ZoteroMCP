//! SQLite connection management (read-only, WAL).

pub mod collections;
pub mod item;
pub mod notes;
pub mod search;

use std::path::Path;

use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::error::{Result, ZoteroError};

#[derive(Debug, Clone, Copy)]
pub struct TypeIds {
    pub note: i64,
    pub attachment: i64,
    pub annotation: i64,
}

impl TypeIds {
    pub fn load(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT typeName, itemTypeID FROM itemTypes \
             WHERE typeName IN ('note','attachment','annotation')",
        )?;
        let mut note = None;
        let mut attachment = None;
        let mut annotation = None;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (name, id) = row?;
            match name.as_str() {
                "note" => note = Some(id),
                "attachment" => attachment = Some(id),
                "annotation" => annotation = Some(id),
                _ => {}
            }
        }
        Ok(Self {
            note: note.ok_or_else(|| ZoteroError::Config("note typeID missing".into()))?,
            attachment: attachment
                .ok_or_else(|| ZoteroError::Config("attachment typeID missing".into()))?,
            annotation: annotation
                .ok_or_else(|| ZoteroError::Config("annotation typeID missing".into()))?,
        })
    }
}

/// Open the Zotero SQLite file read-only and apply safe PRAGMAs.
pub fn open(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags)?;
    // `query_only` is a connection-local pragma — safe on RO handles.
    // We deliberately do NOT set `journal_mode = WAL` here: that writes
    // to the database file, and Zotero already maintains WAL mode itself.
    conn.pragma_update(None, "query_only", "ON")?;
    // SQLite returns SQLITE_BUSY when Zotero holds an exclusive write lock
    // (during a sync, say). 300ms covers ordinary contention; longer waits
    // are the user's signal that something is wrong.
    conn.busy_timeout(Duration::from_millis(300))?;
    Ok(conn)
}

#[cfg(test)]
pub(crate) mod test_db {
    use rusqlite::Connection;

    /// Build an in-memory SQLite database with the minimal subset of the
    /// Zotero schema the queries touch. Returns the open connection.
    pub fn fresh() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(SEED).unwrap();
        conn
    }

    const SCHEMA: &str = r#"
        CREATE TABLE itemTypes (itemTypeID INTEGER PRIMARY KEY, typeName TEXT NOT NULL);
        CREATE TABLE libraries (libraryID INTEGER PRIMARY KEY);
        CREATE TABLE items (
            itemID INTEGER PRIMARY KEY,
            itemTypeID INT NOT NULL,
            dateAdded TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            dateModified TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            libraryID INT NOT NULL DEFAULT 1,
            key TEXT NOT NULL UNIQUE,
            version INT NOT NULL DEFAULT 0,
            synced INT NOT NULL DEFAULT 0
        );
        CREATE TABLE fields (fieldID INTEGER PRIMARY KEY, fieldName TEXT NOT NULL UNIQUE);
        CREATE TABLE itemDataValues (valueID INTEGER PRIMARY KEY, value TEXT);
        CREATE TABLE itemData (
            itemID INT, fieldID INT, valueID INT,
            PRIMARY KEY (itemID, fieldID)
        );
        CREATE TABLE creators (
            creatorID INTEGER PRIMARY KEY,
            firstName TEXT, lastName TEXT
        );
        CREATE TABLE creatorTypes (creatorTypeID INTEGER PRIMARY KEY, creatorType TEXT);
        CREATE TABLE itemCreators (
            itemID INT, creatorID INT, creatorTypeID INT, orderIndex INT,
            PRIMARY KEY (itemID, creatorID, creatorTypeID, orderIndex)
        );
        CREATE TABLE tags (tagID INTEGER PRIMARY KEY, name TEXT);
        CREATE TABLE itemTags (
            itemID INT, tagID INT, type INT DEFAULT 0,
            PRIMARY KEY (itemID, tagID)
        );
        CREATE TABLE collections (
            collectionID INTEGER PRIMARY KEY,
            collectionName TEXT,
            parentCollectionID INT,
            libraryID INT DEFAULT 1,
            key TEXT NOT NULL UNIQUE
        );
        CREATE TABLE collectionItems (
            collectionID INT, itemID INT, orderIndex INT DEFAULT 0,
            PRIMARY KEY (collectionID, itemID)
        );
        CREATE TABLE itemAttachments (
            itemID INTEGER PRIMARY KEY,
            parentItemID INT,
            linkMode INT,
            contentType TEXT,
            path TEXT
        );
        CREATE TABLE itemNotes (
            itemID INTEGER PRIMARY KEY,
            parentItemID INT,
            note TEXT,
            title TEXT
        );
        CREATE TABLE deletedItems (itemID INTEGER PRIMARY KEY, dateDeleted TEXT);
        CREATE TABLE fulltextContent (itemID INTEGER PRIMARY KEY, content TEXT);
    "#;

    // typeIDs mirror live DB: 1=annotation, 3=attachment, 22=journalArticle, 28=note.
    // Two top-level papers, one with PDF attachment + one child note;
    // one trashed paper; one attachment row standalone (should be filtered).
    const SEED: &str = r#"
        INSERT INTO itemTypes(itemTypeID, typeName) VALUES
            (1,'annotation'),(3,'attachment'),(14,'document'),
            (22,'journalArticle'),(28,'note');
        INSERT INTO libraries(libraryID) VALUES (1);
        INSERT INTO fields(fieldID, fieldName) VALUES
            (1,'title'),(2,'abstractNote'),(6,'date'),
            (13,'url'),(19,'volume'),(32,'pages'),
            (38,'publicationTitle'),(59,'DOI'),(76,'issue');

        -- Top-level paper A (has PDF + note child)
        INSERT INTO items(itemID,itemTypeID,key,dateAdded) VALUES
            (10,22,'PAPER001A','2024-01-01 00:00:00');
        INSERT INTO itemDataValues(valueID,value) VALUES
            (100,'Attention Is All You Need'),
            (101,'A landmark transformer paper.'),
            (102,'2017'),
            (103,'NeurIPS'),
            (104,'10.1234/abc');
        INSERT INTO itemData(itemID,fieldID,valueID) VALUES
            (10,1,100),(10,2,101),(10,6,102),(10,38,103),(10,59,104);
        INSERT INTO creators(creatorID,firstName,lastName) VALUES
            (1,'Ashish','Vaswani'),(2,'Noam','Shazeer');
        INSERT INTO creatorTypes(creatorTypeID,creatorType) VALUES (1,'author');
        INSERT INTO itemCreators(itemID,creatorID,creatorTypeID,orderIndex) VALUES
            (10,1,1,0),(10,2,1,1);
        INSERT INTO tags(tagID,name) VALUES (1,'ml'),(2,'transformers');
        INSERT INTO itemTags(itemID,tagID) VALUES (10,1),(10,2);
        INSERT INTO collections(collectionID,collectionName,parentCollectionID,key) VALUES
            (1,'ML Papers',NULL,'COLLA001');
        INSERT INTO collectionItems(collectionID,itemID) VALUES (1,10);

        -- PDF attachment row for paper A (child)
        INSERT INTO items(itemID,itemTypeID,key) VALUES (11,3,'ATTACH001');
        INSERT INTO itemAttachments(itemID,parentItemID,contentType,path) VALUES
            (11,10,'application/pdf','storage:paper-a.pdf');

        -- Note child of paper A
        INSERT INTO items(itemID,itemTypeID,key) VALUES (12,28,'NOTE0001A');
        INSERT INTO itemNotes(itemID,parentItemID,note,title) VALUES
            (12,10,'<p>Great <b>paper</b>!</p>','My note');

        -- Top-level paper B (no PDF)
        INSERT INTO items(itemID,itemTypeID,key) VALUES (20,22,'PAPER002B');
        INSERT INTO itemDataValues(valueID,value) VALUES
            (200,'Diffusion Models'),(201,'2020-06');
        INSERT INTO itemData(itemID,fieldID,valueID) VALUES
            (20,1,200),(20,6,201);

        -- Trashed paper (must be filtered out)
        INSERT INTO items(itemID,itemTypeID,key) VALUES (30,22,'TRASHED01');
        INSERT INTO itemDataValues(valueID,value) VALUES (300,'Old draft');
        INSERT INTO itemData(itemID,fieldID,valueID) VALUES (30,1,300);
        INSERT INTO deletedItems(itemID,dateDeleted) VALUES (30,'2024-06-01');
    "#;
}
