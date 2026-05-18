//! Environment-driven configuration with cross-platform defaults.

use std::path::PathBuf;

use crate::error::{Result, ZoteroError};

#[derive(Debug, Clone)]
pub struct Config {
    pub db_path: PathBuf,
    pub storage_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub converter: Converter,
    /// Template for citation links emitted inside `get_section` content.
    /// Supports two placeholders: `{attachment_key}` and `{page}`.
    /// Default opens the PDF in the Zotero reader at the cited page.
    pub cite_link_template: String,
}

pub const DEFAULT_CITE_LINK_TEMPLATE: &str =
    "zotero://open-pdf/library/items/{attachment_key}?page={page}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Converter {
    Marker,
    PyMuPdf4Llm,
    None,
}

impl Converter {
    fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "marker" => Ok(Self::Marker),
            "pymupdf4llm" => Ok(Self::PyMuPdf4Llm),
            "none" | "" => Ok(Self::None),
            other => Err(ZoteroError::Config(format!("unknown CONVERTER: {other}"))),
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let home = dirs::home_dir()
            .ok_or_else(|| ZoteroError::Config("could not resolve home directory".into()))?;
        let zotero_dir = home.join("Zotero");

        let db_path = env_path("ZOTERO_DB_PATH").unwrap_or_else(|| zotero_dir.join("zotero.sqlite"));
        let storage_dir = env_path("ZOTERO_STORAGE").unwrap_or_else(|| zotero_dir.join("storage"));
        let cache_dir = env_path("ZOTERO_CACHE_DIR").unwrap_or_else(|| storage_dir.clone());

        // pymupdf4llm is the default: pure-Python, no ML model, ~50 MB
        // RSS vs marker's 2-4 GB. Quality is slightly worse on scanned
        // PDFs but the difference is negligible for born-digital papers,
        // and the user can opt into marker via `CONVERTER=marker`.
        let converter = std::env::var("CONVERTER")
            .ok()
            .as_deref()
            .map(Converter::parse)
            .unwrap_or(Ok(Converter::PyMuPdf4Llm))?;

        let cite_link_template = std::env::var("ZOTERO_CITE_LINK_TEMPLATE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CITE_LINK_TEMPLATE.to_string());

        Ok(Self { db_path, storage_dir, cache_dir, converter, cite_link_template })
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}
