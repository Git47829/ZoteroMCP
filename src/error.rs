//! Unified error type for the zotero-mcp library.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZoteroError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("PDF error: {path}: {reason}")]
    Pdf { path: String, reason: String },

    #[error("Converter failed: {0}")]
    Converter(String),

    #[error("Item not found: {key}")]
    NotFound { key: String },

    #[error("Cache write failed: {0}")]
    Cache(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Config error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, ZoteroError>;
