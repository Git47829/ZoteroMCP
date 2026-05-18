//! Shared MCP tool state and handler modules.

pub mod collections;
pub mod item;
pub mod notes;
pub mod search;
pub mod section;
pub mod toc;

use std::sync::Mutex;

use rusqlite::Connection;

use crate::config::Config;
use crate::db::TypeIds;

pub struct AppState {
    pub conn: Mutex<Connection>,
    pub config: Config,
    pub type_ids: TypeIds,
    /// Serializes invocations of the heavy PDF→Markdown converter so
    /// concurrent `get_section` calls don't fork multiple marker processes
    /// and saturate the machine.
    pub conversion_lock: Mutex<()>,
    /// Serializes `lopdf::Document::load` calls from the `get_toc`
    /// bookmark path. Without this, two parallel `get_toc` calls hold
    /// two full-PDF object trees in RAM at once.
    pub bookmark_lock: Mutex<()>,
}
