//! get_item MCP tool.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::item::get_item;
use crate::tools::AppState;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ItemInput {
    pub key: String,
    /// If set, only these field names are returned. Omit for full record.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
}

pub fn handle(state: &Arc<AppState>, input: ItemInput) -> Value {
    let conn = state.conn.lock().expect("db mutex poisoned");
    let fields_owned: Option<Vec<&str>> =
        input.fields.as_ref().map(|v| v.iter().map(String::as_str).collect());
    match get_item(&conn, &state.config, &input.key, fields_owned.as_deref()) {
        Ok(Some(detail)) => {
            serde_json::to_value(detail).unwrap_or_else(|e| json!({"error": e.to_string()}))
        }
        Ok(None) => json!({"error": format!("item not found: {}", input.key)}),
        Err(e) => json!({"error": e.to_string()}),
    }
}
