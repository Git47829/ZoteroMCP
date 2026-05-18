# zotero-mcp

Local-first MCP server that exposes a Zotero library to Claude. Reads
Zotero's SQLite database and storage directory directly — no API key, no
network calls, no Zotero process required.

PDFs are converted to Markdown once on first access, cached permanently
next to the originals, and served section-by-section so Claude can read
only the parts it needs.

## Tools exposed

| Tool               | Token cost    | Use when                                  |
|--------------------|---------------|-------------------------------------------|
| `list_collections` | ~100 total    | Orient at the start of a session          |
| `search_library`   | ~50/result    | Find candidates for any research question |
| `get_item`         | ~200          | Confirm relevance, read abstract/DOI      |
| `get_notes`        | ~500 avg      | When you've annotated the paper           |
| `get_toc`          | ~80           | Before reading any PDF                    |
| `get_section`      | 400–1500      | Targeted reading of one section           |

Targeted research workflow burns ~800–2000 tokens instead of 6000–10000
for naive full-text dumping.

## Prerequisites

- **Rust** 1.75 or newer (this repo built against 1.95).
- **Zotero** installed locally with a populated library.
- **Optional**: one of the PDF→Markdown converters for first-time
  conversion of PDFs that have no embedded bookmarks:
  - [`marker`](https://github.com/VikParuchuri/marker) — highest fidelity,
    multi-GB Python install with optional GPU.
  - [`pymupdf4llm`](https://pypi.org/project/pymupdf4llm/) — lightweight
    Python install (`pip install pymupdf4llm`), CPU-only.

  Without a converter, `get_toc` falls back to Zotero's own
  `fulltextContent` plain text as a single "Full Text" section.

## Build

```sh
cargo build --release
# binary lands at ./target/release/zotero-mcp
```

## Run manually

```sh
ZOTERO_DB_PATH=$HOME/Zotero/zotero.sqlite \
ZOTERO_STORAGE=$HOME/Zotero/storage \
RUST_LOG=info \
./target/release/zotero-mcp
```

The server speaks MCP over stdio. To exercise tools directly:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | ./target/release/zotero-mcp
```

## Claude Desktop config

Add to `~/Library/Application Support/Claude/claude_desktop_config.json`
(macOS) or the platform equivalent:

```json
{
  "mcpServers": {
    "zotero": {
      "command": "/absolute/path/to/zotero-mcp/target/release/zotero-mcp",
      "env": {
        "ZOTERO_DB_PATH": "/Users/yourname/Zotero/zotero.sqlite",
        "ZOTERO_STORAGE": "/Users/yourname/Zotero/storage",
        "CONVERTER": "marker",
        "RUST_LOG": "warn"
      }
    }
  }
}
```

Restart Claude Desktop. The six tools above appear under "zotero".

## Environment variables

| Variable           | Default                       | Purpose                                |
|--------------------|-------------------------------|----------------------------------------|
| `ZOTERO_DB_PATH`   | `~/Zotero/zotero.sqlite`      | Read-only Zotero SQLite database       |
| `ZOTERO_STORAGE`   | `~/Zotero/storage`            | Directory of per-attachment subfolders |
| `ZOTERO_CACHE_DIR` | same as `ZOTERO_STORAGE`      | Where `.md` and `.sections.json` go    |
| `CONVERTER`        | `marker`                      | `marker`, `pymupdf4llm`, or `none`     |
| `RUST_LOG`         | `warn`                        | Tracing filter                         |

## Safety

- The Zotero database is opened with `OpenFlags::SQLITE_OPEN_READ_ONLY`
  and `PRAGMA query_only=ON`. Zotero can stay running while the server
  reads — WAL mode permits concurrent reads.
- The server writes only its own `.md` and `.sections.json` cache files
  beside the original PDFs. It never modifies `zotero.sqlite`.

## Development

```sh
cargo test          # unit tests on in-memory SQLite + synthetic Markdown
cargo clippy        # lints
cargo build --release
```

See `CLAUDE.md` for the full design contract and non-negotiable
constraints.
