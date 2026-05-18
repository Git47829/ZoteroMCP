//! zotero-mcp — local-first MCP server for Zotero libraries.

mod config;
mod db;
mod error;
mod pdf;
mod tools;

use std::sync::{Arc, Mutex};

use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerInfo};
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt};
use tracing_subscriber::EnvFilter;

use crate::db::TypeIds;
use crate::tools::{collections, item, notes, search, section, toc, AppState};

#[derive(Clone)]
pub struct ZoteroServer {
    state: Arc<AppState>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl ZoteroServer {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state, tool_router: Self::tool_router() }
    }

    #[tool(description = "Full-text search across the local Zotero library. Cheapest tool — call first to find candidate items. Returns up to max_results stubs (default 10, cap 50).")]
    async fn search_library(
        &self,
        Parameters(input): Parameters<search::SearchInput>,
    ) -> Result<CallToolResult, McpError> {
        Ok(structured(search::handle(&self.state, input)))
    }

    #[tool(description = "Fetch full metadata for one Zotero item by its 8-char key. Pass `fields` to subset the response.")]
    async fn get_item(
        &self,
        Parameters(input): Parameters<item::ItemInput>,
    ) -> Result<CallToolResult, McpError> {
        Ok(structured(item::handle(&self.state, input)))
    }

    #[tool(description = "List all Zotero collections with parent keys and item counts. Use to orient at start of session.")]
    async fn list_collections(
        &self,
        Parameters(input): Parameters<collections::CollectionsInput>,
    ) -> Result<CallToolResult, McpError> {
        Ok(structured(collections::handle(&self.state, input)))
    }

    #[tool(description = "Fetch all notes attached to an item by parent key.")]
    async fn get_notes(
        &self,
        Parameters(input): Parameters<notes::NotesInput>,
    ) -> Result<CallToolResult, McpError> {
        let state = self.state.clone();
        let value = tokio::task::spawn_blocking(move || notes::handle(&state, input))
            .await
            .map_err(|e| McpError::internal_error(format!("notes join: {e}"), None))?;
        Ok(structured(value))
    }

    #[tool(description = "Return the table of contents for an item's PDF. Builds + caches a structural index on first call.")]
    async fn get_toc(
        &self,
        Parameters(input): Parameters<toc::TocInput>,
    ) -> Result<CallToolResult, McpError> {
        let state = self.state.clone();
        let value = tokio::task::spawn_blocking(move || toc::handle(&state, input))
            .await
            .map_err(|e| McpError::internal_error(format!("toc join: {e}"), None))?;
        Ok(structured(value))
    }

    #[tool(description = "Read one section of an item's PDF, identified by section_id from get_toc. Truncates at max_words (default 2000, cap 4000).")]
    async fn get_section(
        &self,
        Parameters(input): Parameters<section::SectionInput>,
    ) -> Result<CallToolResult, McpError> {
        let state = self.state.clone();
        let value = tokio::task::spawn_blocking(move || section::handle(&state, input))
            .await
            .map_err(|e| McpError::internal_error(format!("section join: {e}"), None))?;
        Ok(structured(value))
    }
}

fn structured(value: serde_json::Value) -> CallToolResult {
    // Wrap non-object values so MCP's structured-content contract holds.
    let obj = if value.is_object() {
        value
    } else {
        serde_json::json!({ "result": value })
    };
    CallToolResult::structured(obj)
}

#[tool_handler]
impl ServerHandler for ZoteroServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "Local Zotero library reader. Workflow: list_collections → search_library → \
                 get_item → get_toc → get_section. Tools are ordered by token cost; prefer \
                 cheaper tools first."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: "zotero-mcp".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Best-effort load of .env from cwd; ignore "not found".
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cfg = config::Config::from_env()?;
    tracing::info!(?cfg, "starting zotero-mcp");

    if !cfg.db_path.exists() {
        anyhow::bail!(
            "Zotero database not found at {}. Set ZOTERO_DB_PATH or install Zotero.",
            cfg.db_path.display()
        );
    }

    let conn = db::open(&cfg.db_path)?;
    let type_ids = TypeIds::load(&conn)?;
    let state = Arc::new(AppState {
        conn: Mutex::new(conn),
        config: cfg,
        type_ids,
        conversion_lock: Mutex::new(()),
        bookmark_lock: Mutex::new(()),
    });

    let server = ZoteroServer::new(state);
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
