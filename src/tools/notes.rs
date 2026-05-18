//! get_notes MCP tool.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::notes::get_notes;
use crate::tools::AppState;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NotesInput {
    pub key: String,
}

pub fn handle(state: &Arc<AppState>, input: NotesInput) -> Value {
    let conn = state.conn.lock().expect("db mutex poisoned");
    match get_notes(&conn, &input.key) {
        Ok(list) => serde_json::to_value(list).unwrap_or_else(|e| json!({"error": e.to_string()})),
        Err(e) => json!({"error": e.to_string()}),
    }
}
