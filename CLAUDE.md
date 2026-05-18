# CLAUDE.md — zotero-mcp

This file tells Claude Code everything it needs to know to work on this
project autonomously. Read it fully before writing any code.

---

## What this project is

A local-first MCP server written in Rust. It gives Claude read access to
a Zotero research library by reading Zotero's SQLite database and local
file system directly — no Zotero API key, no network calls, no Zotero
process required.

PDFs are converted to Markdown once on first access, cached permanently
next to the originals, then served to Claude section-by-section via a
table-of-contents interface. The goal is maximum information density per
token: Claude reads only the sections it needs, not entire papers.

---

## Non-negotiable constraints

- **Never write to `zotero.sqlite`**. It is always opened read-only.
  Only files we create (`.md`, `.sections.json`) may be written to disk.
- **Never expose internal Zotero `itemID`s** (numeric). Always use the
  8-character alphanumeric `items.key` field in every public API surface.
- **Filter out notes, attachments, and annotations from search results.**
  In a real Zotero schema the typeIDs are `annotation = 1`, `attachment = 3`,
  `note = 28` (these values can shift across Zotero versions — never
  hardcode). At connection open, look them up once via
  `SELECT itemTypeID FROM itemTypes WHERE typeName IN ('note','attachment','annotation')`
  and cache them in `AppState`. Top-level filter must also exclude items
  that appear as a child via `itemAttachments.parentItemID` or
  `itemNotes.parentItemID`, and items present in `deletedItems`. The
  `items` table itself has **no `parentItemID` column** — parent links
  live on the child tables.
- **Hard cap search results at 50**. Default is 10. Reject values above 50.
- **Hard cap `get_section` content at 4000 words**. Default is 2000. If a
  section exceeds this, split it and update the cached `SectionMap`.
- **Never panic on bad PDF input**. All PDF operations must return `Result`
  and degrade gracefully (see error handling section).

---

## Zotero database schema

The database lives at `~/Zotero/zotero.sqlite` (configurable via
`ZOTERO_DB_PATH`). It uses WAL journal mode. Always open with:

```sql
PRAGMA query_only = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
```

Key tables and their purpose:

```
items              key (8-char), itemTypeID, dateAdded
itemData           itemID + fieldID → valueID (join to get metadata)
itemDataValues     valueID → value string (title, abstract, DOI, etc.)
fields             fieldID → fieldName ("title", "abstractNote", "DOI", …)
creators           creatorID → firstName, lastName
itemCreators       itemID + creatorID + orderIndex + creatorTypeID
collections        collectionID, collectionKey, collectionName, parentCollectionID
collectionItems    collectionID + itemID
itemAttachments    itemID, parentItemID, path, contentType, key
itemNotes          itemID, parentItemID, note (HTML), key
tags               tagID → name
itemTags           itemID + tagID
fulltextContent    itemID → content (plain text, Zotero's own index)
```

**PDF path resolution**: `itemAttachments.path` is stored as
`storage:FILENAME.pdf`. The actual file is at:
`{ZOTERO_STORAGE}/{attachmentKey}/{FILENAME.pdf}`

where `attachmentKey` is `items.key` for the attachment row (not the
parent item key). Always `stat` the file before opening it.

**Author ordering**: sort by `itemCreators.orderIndex` ascending.
Format as `"LastName, FirstName"`. For institutional authors where
`firstName` is empty, use `lastName` alone.

**Year extraction**: the `date` field in `itemDataValues` is a free-text
string (e.g. `"2023"`, `"2023-04"`, `"January 2023"`). Extract the
4-digit year with a regex. Return `None` if no year can be parsed.

---

## Project structure

```
zotero-mcp/
├── Cargo.toml
├── CLAUDE.md                      ← this file
├── PLAN.md                        ← phased build plan with prompts
├── README.md                      ← user-facing docs
├── .env.example
│
└── src/
    ├── main.rs                    ← rmcp server setup, tool registration
    ├── config.rs                  ← env-based config with defaults
    ├── error.rs                   ← ZoteroError enum (thiserror)
    │
    ├── db/
    │   ├── mod.rs                 ← open connection, set PRAGMAs
    │   ├── search.rs              ← search_items()
    │   ├── item.rs                ← get_item()
    │   ├── collections.rs         ← list_collections()
    │   └── notes.rs               ← get_notes()
    │
    ├── pdf/
    │   ├── mod.rs
    │   ├── bookmarks.rs           ← lopdf outline extraction → Vec<TocEntry>
    │   ├── converter.rs           ← shell out to marker/pymupdf4llm, cache .md
    │   ├── cache.rs               ← load/save SectionMap as .sections.json
    │   └── splitter.rs            ← split .md into sections by heading
    │
    └── tools/
        ├── mod.rs                 ← shared AppState, tool registration helpers
        ├── search.rs              ← search_library MCP tool
        ├── item.rs                ← get_item MCP tool
        ├── collections.rs         ← list_collections MCP tool
        ├── notes.rs               ← get_notes MCP tool
        ├── toc.rs                 ← get_toc MCP tool
        └── section.rs             ← get_section MCP tool
```

---

## Dependencies (Cargo.toml)

```toml
[dependencies]
rmcp            = { version = "0.16", features = ["server", "transport-io"] }
tokio           = { version = "1",    features = ["full"] }
rusqlite        = { version = "0.31", features = ["bundled"] }
serde           = { version = "1",    features = ["derive"] }
serde_json      = "1"
lopdf           = "0.34"
pulldown-cmark  = "0.11"
anyhow          = "1"
thiserror       = "1"
tracing         = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
dirs            = "5"
regex           = "1"
slug            = "0.1"
```

Do not add `reqwest`, `dashmap`, or any HTTP client — all data is local.

---

## Configuration

All config comes from environment variables. `config.rs` resolves them
with `std::env::var`, falling back to defaults via `dirs::home_dir()`.

| Variable                    | Default                        | Notes                                                                 |
|-----------------------------|--------------------------------|-----------------------------------------------------------------------|
| `ZOTERO_DB_PATH`            | `~/Zotero/zotero.sqlite`       | Path to Zotero's SQLite database                                      |
| `ZOTERO_STORAGE`            | `~/Zotero/storage`             | Directory containing item folders                                     |
| `ZOTERO_CACHE_DIR`          | same as `ZOTERO_STORAGE`       | Where .md and .sections.json go                                       |
| `CONVERTER`                 | `pymupdf4llm`                  | `marker`, `pymupdf4llm`, or `none`                                    |
| `ZOTERO_CITE_LINK_TEMPLATE` | `zotero://open-pdf/library/items/{attachment_key}?page={page}` | Citation URL template; supports `{attachment_key}` and `{page}` placeholders |
| `RUST_LOG`                  | `warn`                         | Tracing filter                                                        |

`Config` is a plain struct derived with `Debug`. Construct it once in
`main.rs` and pass it around in `AppState`.

---

## AppState

Shared across all tool handlers via `Arc<AppState>`:

```rust
pub struct AppState {
    pub conn: Mutex<rusqlite::Connection>,
    pub config: Config,
}
```

Use `Mutex<Connection>` (std, not tokio) — SQLite operations are fast
and synchronous. Do not use a connection pool; a single read-only
connection with WAL is sufficient.

---

## The six MCP tools

Implement each in `src/tools/{name}.rs` as an async function that accepts
`Arc<AppState>` and a typed input struct. Register all six in `main.rs`.

### 1. `search_library` — cheapest, always first

```
Input:
  query         String    required   full-text match on title + abstract
  author        String?   optional
  year          i32?      optional
  tag           String?   optional
  collection_key String?  optional   use collections.key, not name
  max_results   u32?      optional   default 10, hard cap 50

Output: Vec<ItemStub>

ItemStub {
  key: String,         // 8-char Zotero key
  title: String,
  authors: Vec<String>,
  year: Option<i32>,
  item_type: String,
  tags: Vec<String>,
  has_pdf: bool,
}
```

Token target: ~50 tokens per stub. Do not include abstract here.

### 2. `get_item` — full metadata, one item

```
Input:
  key    String    required
  fields Vec<String>?  optional  e.g. ["abstract", "doi", "url"]
                                 if omitted, return all fields

Output: ItemDetail

ItemDetail {
  key, title, authors, year, item_type,
  abstract_note, doi, url, publication,
  volume, issue, pages, tags, collections,
  date_added, pdf_path,
}
```

Token target: ~200 tokens. Omit null fields from JSON output.

### 3. `list_collections` — navigation aid

```
Input:  none

Output: Vec<CollectionNode>

CollectionNode {
  key: String,
  name: String,
  parent_key: Option<String>,
  item_count: usize,
}
```

Token target: ~20 tokens per node. Return the full flat list; let Claude
build the tree mentally.

### 4. `get_notes` — annotations and notes

```
Input:
  key   String   required   parent item key

Output: Vec<Note>

Note {
  key: String,
  title: Option<String>,
  content: String,         // HTML stripped to plain text
  date_modified: String,
}
```

Strip HTML from `itemNotes.note` with a simple tag-removal pass (no
external HTML parser needed — a regex over `<[^>]+>` is sufficient here).
Token target: ~500 tokens average.

### 5. `get_toc` — table of contents, ~80 tokens

```
Input:
  key   String   required   item key (not attachment key)

Output:
{
  key: String,
  title: String,
  source: "pdf_bookmarks" | "markdown_headings" | "chunked"
        | "no_pdf" | "file_missing" | "encrypted" | "no_converter",
  sections: Vec<TocEntry>,
  total_words: u32,
}

TocEntry {
  id: String,           // URL-safe slug, e.g. "methods", "experiment-1"
  title: String,
  level: u8,            // 1 = top-level section
  word_estimate: u32,
}
```

**Resolution order** (stop at first success):
1. Resolve `pdf_path` from `itemAttachments` — if none, return `no_pdf`
2. `stat` the file — if missing, return `file_missing`
3. Check for cached `.sections.json` — if present, return it immediately
4. Try `lopdf` bookmark extraction → if bookmarks found, use as structure
5. Run PDF→Markdown conversion (shell out to converter)
6. Split Markdown by headings → build and cache `SectionMap`
7. If converter is `"none"` and no bookmarks, fall back to
   `fulltextContent` table and return `no_converter` source

Boilerplate headings to strip from section list:
`["References", "Bibliography", "Acknowledgements", "Acknowledgments",
  "Funding", "Conflict of Interest", "Disclosure", "Appendix"]`
(still include them in the cached full text — just omit from the ToC)

### 6. `get_section` — the actual content

```
Input:
  key         String   required   item key
  section_id  String   required   from get_toc output
  max_words   u32?     optional   default 2000, hard cap 4000

Output:
{
  key: String,
  section_id: String,
  title: String,
  content: String,            // Markdown text with inline citation links
  word_count: u32,
  total_sections: u32,
  attachment_key: String,     // 8-char Zotero attachment key
  start_page: u32?,           // 1-based; omitted when unknown
  end_page: u32?,             // 1-based; omitted when unknown
  cite_link: String?,         // resolved URL for start_page
}
```

The returned `content` has every `<!--ZMCP_PAGE:N-->` sentinel rewritten
to a clickable markdown link of the form `[p.N](<cite_link>)`, where
`<cite_link>` is built from `ZOTERO_CITE_LINK_TEMPLATE`. With the default
template, clicking opens the PDF in Zotero's reader at the cited page.

The response also includes `cite_markdown`, a ready-to-paste clickable
markdown of the form `[<Section Title> (p.N)](<cite_link>)` (or
`p.N–M` for multi-page sections). Server-level `instructions` tell the
model to paste this verbatim whenever it cites the section, so the user
sees a clickable Zotero deep link rather than just a key.

`get_toc` mirrors the same convention: every entry carries `cite_link`
and `cite_markdown` when page data is known.

If the section exceeds `max_words`, truncate and append a note:
`"\n\n[Truncated at {max_words} words. Call get_section again with the same section_id — this section continues.]"`
Do not split into sub-chunks silently; be explicit.

If `SectionMap` is not cached, call the `get_toc` logic first to build it,
then return the section. This makes `get_section` callable without a prior
`get_toc` call.

---

## PDF pipeline internals

### `pdf/bookmarks.rs`

Use `lopdf::Document::load()`. Access `doc.get_toc()` or traverse the
`/Outlines` object in the document catalog manually if the high-level API
is unavailable. Return `Vec<TocEntry>` in document order.

If lopdf returns any error (encrypted, corrupted, no outline), log a
`tracing::warn!` and return `Ok(vec![])` — never propagate the error.

### Page sentinels for citations

Both converters now emit per-page markers into the cached `.md` file
so the splitter can attach a page range to every `SectionIndex`:

```
<!--ZMCP_PAGE:N-->
```

- 1-based page numbers, matching Zotero's reader.
- HTML comment so markdown renderers ignore it, pulldown-cmark emits it
  as `Event::Html` (outside any heading), and `clean_markdown` is
  explicitly allowlisted to preserve them.
- `pymupdf4llm` is invoked with `page_chunks=True`; we glue the chunks
  back together with a sentinel before each page's text.
- `marker` is invoked with `--paginate_output`; the `{N}-----...`
  separators marker writes are post-processed into sentinels by
  `normalize_marker_page_breaks` in `pdf/converter.rs`.
- The Zotero `fulltextContent` fallback has no page boundaries, so
  `start_page`/`end_page` stay `None` for that source.

### Cache schema version

`SectionIndexMap` carries a `schema_version: u32` field. Current
version is `CACHE_SCHEMA_VERSION = 1` (defined in `src/pdf/mod.rs`).
`cache::load_index` deletes any cache with `schema_version <
CACHE_SCHEMA_VERSION` and returns `None`, forcing the next call to
rebuild via the converter and pick up page sentinels. Pre-citation
caches will therefore be regenerated once on first access — this is
intentional and documented; bump the constant when a future format
change invalidates v1 caches.

### `pdf/converter.rs`

Check for cached `.md` file first:
```
{ZOTERO_CACHE_DIR}/{attachmentKey}/{stem}.md
```
If it exists and is non-empty, return the path immediately (cache hit).

Otherwise shell out synchronously using `std::process::Command`:

```
marker:
  marker {pdf_path} --output-dir {cache_dir}

pymupdf4llm:
  python3 -c "
    import pymupdf4llm, pathlib
    md = pymupdf4llm.to_markdown('{pdf_path}')
    pathlib.Path('{md_path}').write_text(md)
  "
```

Capture stderr. If the command exits non-zero or is not found, return a
descriptive `Err`. Do not retry — report the failure up to `get_toc` which
will fall back to `fulltextContent`.

### `pdf/splitter.rs`

Parse the `.md` file with `pulldown-cmark`. Walk events:
- `Event::Start(Tag::Heading(level, ..))` → start of new section
- Collect text content until next heading of same or higher level

Build slugs with the `slug` crate: `slug::slugify(&title)`.

Word count: split on whitespace, count tokens. Simple, fast, consistent.

Strip these patterns before caching (they inflate token cost without value):
- Lines matching `^\d+$` (page numbers standing alone)
- Repeated journal/conference name headers (heuristic: same short line
  appearing more than 3 times in the document)
- Null bytes and non-UTF-8 sequences (use `String::from_utf8_lossy`)

### `pdf/cache.rs`

Store as pretty-printed JSON (readable for debugging):
```
{pdf_stem}.sections.json
```

```rust
pub fn load_section_map(pdf_path: &Path) -> Option<SectionMap>
pub fn save_section_map(pdf_path: &Path, map: &SectionMap) -> Result<()>
pub fn get_section_content(pdf_path: &Path, section_id: &str) -> Result<Option<Section>>
```

If `save_section_map` fails (e.g. read-only filesystem), log a warning but
do not error — serve the content from memory for this request.

---

## Error handling

Define a single `ZoteroError` enum in `src/error.rs` using `thiserror`:

```rust
#[derive(Debug, thiserror::Error)]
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
}
```

MCP tool handlers must catch all errors and return a structured JSON error
response — never let an error bubble up to rmcp as a panic or unhandled
`Result::Err`. Pattern:

```rust
match result {
    Ok(data) => Ok(serde_json::to_value(data)?),
    Err(e) => Ok(serde_json::json!({ "error": e.to_string() })),
}
```

---

## Testing

Every `db/` module must have unit tests using an in-memory SQLite database
with the same schema as Zotero. Build the minimal schema in a `test_db()`
helper that all tests share.

Every `pdf/` module must have unit tests on synthetic data (a hand-written
Markdown string, not a real PDF).

Run tests with:
```
cargo test -- --nocapture
```

Do not add integration tests that require a real Zotero database to be
present. Tests must pass in CI with no external files.

---

## Build and lint

After every phase:
```
cargo build          # must succeed with zero errors
cargo clippy         # must produce zero warnings
cargo test           # all tests must pass
```

For the final binary:
```
cargo build --release
```

Target: binary under 15MB, cold startup under 50ms.

Do not use `#[allow(unused)]` or `#[allow(dead_code)]` to silence
warnings — fix them.

---

## Coding style

- Use `anyhow::Result` in `main.rs` and binary entry points.
- Use `ZoteroError` in library code (`db/`, `pdf/`, `tools/`).
- All public functions must have a doc comment (`///`).
- Prefer `?` over `unwrap()` everywhere except tests.
- Use `tracing::debug!` for per-call logging, `tracing::warn!` for
  recoverable problems, `tracing::error!` for unexpected failures.
- Format all SQL as multiline string literals with consistent indentation.
  Use named parameters (`:key`, `:query`) not positional `?`.
- JSON output: use `#[serde(skip_serializing_if = "Option::is_none")]`
  on all optional fields to keep responses compact.

---

## Common mistakes to avoid

**SQLite:**
- Do not use `itemID` in any public output — always `items.key`.
- `itemTypeID` values **vary across Zotero installs**. The hard-coded
  "1 = note, 14 = attachment" claim in earlier drafts was wrong (in the
  reference DB those IDs are `annotation = 1`, `attachment = 3`,
  `note = 28`). Resolve IDs by `typeName` at startup and cache them.
- `items` has **no** `parentItemID` column. To filter to top-level
  library items, exclude `itemTypeID` ∈ {note, attachment, annotation},
  and exclude any `itemID` that appears as a child in
  `itemAttachments.parentItemID` or `itemNotes.parentItemID`, plus any
  `itemID` in `deletedItems`.
- Field IDs also vary by install. Look up by `fields.fieldName` rather
  than hardcoding fieldID literals.
- The `date` field is free text — never cast it directly to integer.
- Always join through `itemDataValues` to get field values; the schema
  is fully normalised.

**PDF:**
- `itemAttachments.path` starts with `storage:` — strip this prefix
  before constructing the file path.
- `attachmentKey` is `items.key` for the *attachment row*, not the parent.
  The folder name under `storage/` uses the attachment's key.
- lopdf can hang on malformed PDFs. Set a file size check (skip files
  over 200MB) and consider a timeout if the platform supports it.

**MCP:**
- Tool names must be `snake_case` strings matching exactly what is
  documented here. Do not rename them.
- All tool inputs must be JSON-schema-compatible. Define input structs
  with `serde::Deserialize` and derive `schemars::JsonSchema` if rmcp
  requires it for tool registration.

---

## What good output looks like

Claude's ideal workflow when answering a research question:

```
1. list_collections()                 → orient to library structure
2. search_library("query", ...)       → find candidates (~50 tok/result)
3. get_item("KEY")                    → confirm relevance, read abstract
4. get_toc("KEY")                     → see section structure (~80 tok)
5. get_section("KEY", "methods")      → read one section (~800 tok)
6. get_section("KEY", "results")      → read another if needed
```

Total token cost for a targeted question: 800–2000 tokens.
Naive full-text approach: 6000–10000 tokens.

The architecture exists to make option 1 the default behaviour.
