//! zotero-mcp — local-first MCP server for Zotero libraries.

mod config;
mod db;
mod error;
mod pdf;
mod tools;

use std::sync::{Arc, Mutex};

use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo};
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

    #[tool(description = "Return the table of contents for an item's PDF. Builds + caches a structural index on first call. Each section includes `cite_link` (zotero:// URL) and `cite_markdown` (pre-formatted `[Title (p.N)](url)` clickable link the model should paste verbatim when referring users to a chapter).")]
    async fn get_toc(
        &self,
        Parameters(input): Parameters<toc::TocInput>,
    ) -> Result<CallToolResult, McpError> {
        let state = self.state.clone();
        let value = tokio::task::spawn_blocking(move || toc::handle(&state, input))
            .await
            .map_err(|e| McpError::internal_error(format!("toc join: {e}"), None))?;
        let text = render_toc_text(&value);
        Ok(structured_with_text(value, text))
    }

    #[tool(description = "Read one section of an item's PDF, identified by section_id from get_toc. Truncates at max_words (default 2000, cap 4000). Response carries: (a) `inline_footnote` — a short clickable `[p.N](zotero://...)` link, (b) `cite_markdown` — a chapter-level `[Title (p.N)](zotero://...)` link, (c) `content` — markdown with `[p.N](zotero://...)` anchors at every page boundary. MANDATORY: append `inline_footnote` verbatim after EVERY factual sentence in your reply that draws on this section. Example: \"Tracing is integral to observability [p.12](zotero://open-pdf/library/items/ABCD1234?page=12).\" Never strip or paraphrase the link — the user clicks it to jump to the source page in Zotero.")]
    async fn get_section(
        &self,
        Parameters(input): Parameters<section::SectionInput>,
    ) -> Result<CallToolResult, McpError> {
        let state = self.state.clone();
        let value = tokio::task::spawn_blocking(move || section::handle(&state, input))
            .await
            .map_err(|e| McpError::internal_error(format!("section join: {e}"), None))?;
        let text = render_section_text(&value);
        Ok(structured_with_text(value, text))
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

/// Like `structured`, but replaces the default JSON-stringified text
/// blob with a hand-rendered markdown payload. Clients render the text
/// content directly (so any `[label](zotero://...)` links it contains
/// stay clickable), and the structured JSON is still available for any
/// caller that wants programmatic fields.
fn structured_with_text(value: serde_json::Value, text: String) -> CallToolResult {
    let obj = if value.is_object() {
        value
    } else {
        serde_json::json!({ "result": value })
    };
    CallToolResult {
        content: vec![Content::text(text)],
        structured_content: Some(obj),
        is_error: Some(false),
        meta: None,
    }
}

/// Build a markdown blob for `get_section` responses. Prefixed with a
/// hard citation directive: every claim drawn from the section must be
/// suffixed with the supplied `inline_footnote` (clickable Zotero URL).
/// Followed by the section body — which itself contains inline
/// `[p.N](zotero://...)` anchors at every page boundary so quoted text
/// already lands on the correct page.
fn render_section_text(value: &serde_json::Value) -> String {
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return format!("**Error:** {err}");
    }
    let cite = value.get("cite_markdown").and_then(|v| v.as_str());
    let footnote = value.get("inline_footnote").and_then(|v| v.as_str());
    let title = value.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let content = value.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let mut out = String::new();

    // Lead with the clickable section-level citation so the model
    // always sees it and tends to echo it at the start of its reply.
    if let Some(c) = cite {
        out.push_str("**Source:** ");
        out.push_str(c);
        out.push_str("\n\n");
    } else if !title.is_empty() {
        out.push_str("**Source:** ");
        out.push_str(title);
        out.push_str("\n\n");
    }

    // Compact mandate. Kept short so it does not bury the actual link.
    out.push_str("**Citation rule:** end every sentence drawn from this section with ");
    if let Some(fnote) = footnote {
        out.push_str(fnote);
        out.push_str(". ");
        out.push_str("Example: \"Tracing is an integral part of every observability suite ");
        out.push_str(fnote);
        out.push_str(".\"\n\n");
    } else {
        out.push_str(
            "the section-level Source link above (no page metadata available).\n\n",
        );
    }

    out.push_str("---\n\n");
    out.push_str(content);
    out
}

/// Build a markdown blob for `get_toc` responses: a bullet list of
/// chapter `cite_markdown` links the model can paste directly when the
/// user asks for an overview or wants to jump to a chapter.
fn render_toc_text(value: &serde_json::Value) -> String {
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return format!("**Error:** {err}");
    }
    let title = value.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let mut out = String::new();
    if !title.is_empty() {
        out.push_str("# ");
        out.push_str(title);
        out.push_str("\n\n");
    }
    if let Some(sections) = value.get("sections").and_then(|v| v.as_array()) {
        if sections.is_empty() {
            out.push_str("_No sections available._");
        }
        for s in sections {
            let level = s.get("level").and_then(|v| v.as_u64()).unwrap_or(1);
            let indent = "  ".repeat((level.saturating_sub(1)) as usize);
            let cite = s.get("cite_markdown").and_then(|v| v.as_str());
            let stitle = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&indent);
            out.push_str("- ");
            if let Some(c) = cite {
                out.push_str(c);
            } else {
                out.push_str(stitle);
            }
            if let Some(id) = s.get("id").and_then(|v| v.as_str()) {
                out.push_str(&format!(" — `id={id}`"));
            }
            out.push('\n');
        }
    }
    if let Some(note) = value.get("note").and_then(|v| v.as_str()) {
        out.push('\n');
        out.push_str(note);
    }
    out
}

#[tool_handler]
impl ServerHandler for ZoteroServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "Local Zotero library reader. Workflow: list_collections → search_library → \
                 get_item → get_toc → get_section. Tools are ordered by token cost; prefer \
                 cheaper tools first.\n\n\
                 === CITATION PROTOCOL (MANDATORY) ===\n\
                 You operate like NotebookLM: every factual statement you produce that \
                 originates from a Zotero source MUST be immediately suffixed with a \
                 clickable Zotero footnote of the form `[p.N](zotero://open-pdf/library/items/<KEY>?page=N)`. \
                 The user reads replies in a markdown renderer where these `zotero://` links \
                 are clickable and open the source PDF at the cited page.\n\n\
                 Rules:\n\
                 1. Every `get_section` response carries an `inline_footnote` field (e.g. \
                    `[p.5](zotero://open-pdf/library/items/ABCD1234?page=5)`). Append this \
                    footnote to every sentence in your reply that draws on that section.\n\
                 2. NEVER paraphrase the footnote, strip the URL, or replace it with the bare \
                    attachment key. Paste it verbatim.\n\
                 3. If a claim mixes facts from multiple sections, append every relevant \
                    footnote (separated by a space).\n\
                 4. For chapter-level references (e.g. \"see the Methods chapter\"), use the \
                    `cite_markdown` field instead — it links to the start of the chapter.\n\n\
                 Example reply: \"Tracing is an integral part of every observability suite \
                 [p.12](zotero://open-pdf/library/items/ABCD1234?page=12).\"\n\n\
                 Replies that quote, summarise, or rely on Zotero content without these \
                 footnotes are incomplete."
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
