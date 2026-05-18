//! list_collections MCP tool.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::collections::list_collections;
use crate::tools::AppState;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CollectionsInput {}

pub fn handle(state: &Arc<AppState>, _input: CollectionsInput) -> Value {
    let conn = state.conn.lock().expect("db mutex poisoned");
    match list_collections(&conn, &state.type_ids) {
        Ok(list) => serde_json::to_value(list).unwrap_or_else(|e| json!({"error": e.to_string()})),
        Err(e) => json!({"error": e.to_string()}),
    }
}
