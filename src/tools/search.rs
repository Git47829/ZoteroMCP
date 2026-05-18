//! search_library MCP tool.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::search::{search_items, DEFAULT_RESULTS, MAX_RESULTS_CAP};
use crate::tools::AppState;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchInput {
    /// Full-text match against title and abstract.
    pub query: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub collection_key: Option<String>,
    /// Defaults to 10. Hard cap 50.
    #[serde(default)]
    pub max_results: Option<u32>,
}

pub fn handle(state: &Arc<AppState>, input: SearchInput) -> Value {
    let max = input
        .max_results
        .map(|n| (n as usize).min(MAX_RESULTS_CAP))
        .unwrap_or(DEFAULT_RESULTS);

    let conn = state.conn.lock().expect("db mutex poisoned");
    match search_items(
        &conn,
        &state.type_ids,
        input.query.trim(),
        input.author.as_deref(),
        input.year,
        input.tag.as_deref(),
        input.collection_key.as_deref(),
        max,
    ) {
        Ok(stubs) => serde_json::to_value(stubs).unwrap_or_else(|e| json!({"error": e.to_string()})),
        Err(e) => json!({"error": e.to_string()}),
    }
}
