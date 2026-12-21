<div align="center">
  <h1>
    <img src="../assets/thoth_icon_256.png" alt="Thoth Icon" width="75" style="vertical-align: middle;"/>
    Thoth MCP Server
  </h1>
  <p><em>Expose Thoth's JSON/NDJSON inspection capabilities to AI assistants</em></p>
</div>

<div align="center">

[![CI](https://github.com/anitnilay20/thoth/workflows/CI/badge.svg)](https://github.com/anitnilay20/thoth/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

</div>

Thoth includes a built-in [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) server that lets AI assistants — Claude, GitHub Copilot, Cursor, and others — open data files, query them with SQL, and inspect individual records.

The MCP server runs as a **headless subprocess** (no GUI) over a stdio JSON-RPC transport. It uses Thoth's DuckDB-backed file engine.

---

## Quick Start

### 1. Build Thoth

```bash
git clone https://github.com/anitnilay20/thoth.git
cd thoth
cargo build --release
```

### 2. Register with Your AI Client

All MCP clients use the same pattern — point them at the `thoth` binary with `mcp serve` arguments.

#### Claude Desktop

Add to `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows):

```json
{
  "mcpServers": {
    "thoth": {
      "command": "/path/to/thoth",
      "args": ["mcp", "serve"]
    }
  }
}
```

#### Claude Code (CLI)

```bash
claude mcp add --transport stdio thoth -- /path/to/thoth mcp serve
```

#### GitHub Copilot in VS Code

Create `.vscode/mcp.json` in your workspace. If the file already exists, add `thoth` to its `servers` object.

Replace `/path/to/thoth` with the path to your Thoth executable. On Windows, use forward slashes (`C:/Tools/thoth.exe`) or double each backslash (`C:\\Tools\\thoth.exe`) so the path is valid JSON.

```json
{
  "servers": {
    "thoth": {
      "type": "stdio",
      "command": "/path/to/thoth",
      "args": [
        "mcp",
        "serve"
      ]
    }
  }
}
```

#### Cursor

Add to `~/.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "thoth": {
      "command": "/path/to/thoth",
      "args": ["mcp", "serve"]
    }
  }
}
```

#### Any MCP Client

The server uses **stdio transport** (stdin/stdout JSON-RPC), which is supported by all MCP-compatible clients. Use the same pattern:

```text
command: /path/to/thoth
args:    mcp serve
```

> **Note:** After registering, restart your AI client. MCP servers are loaded at session startup.

### 3. Use It

Start a new session in your AI client and ask:

> "Use thoth to open `data.ndjson`, show me the schema, and use SQL to count records by status"

---

## Available Tools

Run `thoth mcp list-tools` to see the tools registered in your build.

### Core Tools

| Tool | Description |
|------|-------------|
| `open_file` | Open a data file and return its handle and SQL table alias. |
| `close_file` | Close a previously opened file, freeing its resources. |
| `get_file_info` | Get metadata: file path, detected format, and record count. |
| `get_record` | Retrieve a single record by zero-based index. |
| `get_record_count` | Get the total number of top-level records. |
| `query_file` | Query an open file with SQL. |

### Data Tools

| Tool | Description |
|------|-------------|
| `get_value_at_path` | Extract a nested value using dot-notation (e.g. `user.address.city`, `items[2].name`). |
| `extract_keys` | List all unique keys found across records, optionally at a nested path. |
| `sample_records` | Return a sample of records: `first` (default), `last`, or `even` (evenly spaced). |
| `get_schema` | Infer a JSON schema from sampled records — types, properties, and required fields. |

---

## Tool Reference

### open_file

Opens a file and returns a handle for use with other tools. Thoth automatically detects the format.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `path` | string | ✅ | Absolute or relative path to the file |

**Returns:** `{ handle, path, file_type, record_count, alias }`

**JSON formats:**
- **NDJSON** (`.ndjson`, `.jsonl`) — Newline-delimited JSON
- **JSON Array** (`.json`) — Files containing a top-level array
- **JSON Object** (`.json`, `.geojson`) — Files containing a single object

---

### close_file

Closes a file and frees its resources.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |

---

### get_file_info

Returns metadata about an open file.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |

**Returns:** `{ handle, path, file_type, record_count, alias }`

---

### get_record

Retrieves a single JSON record by index.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `index` | number | ✅ | Zero-based record index |

**Returns:** `{ index, record }` where `record` is the pretty-printed JSON string.

---

### get_record_count

Returns the total number of top-level records.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |

**Returns:** `{ record_count }`

---

### query_file

Use `query_file` to select rows from an open file. Reference the table alias returned by `open_file` in the SQL and pass the handle separately.

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `sql` | string | ✅ | SQL statement, for example `SELECT * FROM logs WHERE status = 'failed'` when the alias is `logs` |
| `max_rows` | integer | | Maximum rows to return. Defaults to 100. |

The result includes the file's `alias` and source `columns`, the query's `rows`, and the number of rows returned in `row_count`. Check `error` for a query failure.

---

### get_value_at_path

Extract a specific nested value from a record.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `index` | number | ✅ | Zero-based record index |
| `path` | string | ✅ | Dot-notation path (e.g. `user.address.city`, `items[2].name`) |

**Returns:** `{ value, path, value_type }`

---

### extract_keys

Discover all unique keys across records.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `path` | string | | Nested path to inspect (e.g. `"user"` for keys under the user object). Empty = top-level |
| `sample_size` | number | | Number of records to sample. Default: `100` |

**Returns:** `{ keys: [...], records_sampled }`

---

### sample_records

Return a representative sample of records.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `count` | number | | Number of records. Default: `5` |
| `strategy` | string | | `"first"` (default), `"last"`, or `"even"` (evenly spaced) |

**Returns:** `{ records: [{ index, record }], total_records, strategy }`

---

### get_schema

Infer a JSON schema from the data.

**Parameters:**

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `handle` | string | ✅ | Handle returned by `open_file` |
| `sample_size` | number | | Records to sample. Default: `50` |

**Returns:** `{ schema: { type, properties, required }, records_sampled }`

---

## Architecture

```text
┌──────────────────────────────────────────────────────┐
│                    AI Client                         │
│            (Claude / Copilot / Rovo / Cursor)        │
└────────────────────┬─────────────────────────────────┘
                     │ JSON-RPC over stdio
                     ▼
┌──────────────────────────────────────────────────────┐
│              Thoth MCP Server                        │
│                                                      │
│  ┌─────────────┐  ┌──────────┐  ┌─────────────────┐ │
│  │ ServerState  │  │  Tools   │  │  ServerHandler   │ │
│  │ (file mgmt)  │  │ (router) │  │ (rmcp + stdio)  │ │
│  └──────┬──────┘  └────┬─────┘  └─────────────────┘ │
│         │              │                              │
│  ┌──────▼──────────────▼────────────────────────────┐│
│  │           Thoth Core (shared with GUI)            ││
│  │                                                   ││
│  │    File loaders      DuckDB SQL     Record window ││
│  └───────────────────────────────────────────────────┘│
└──────────────────────────────────────────────────────┘
```

### Key Design Decisions

- **Early branching**: `thoth mcp serve` branches in `main()` **before** any GUI initialization. No windows open, no GPU context created.
- **stdout discipline**: All diagnostic output goes to stderr. stdout is reserved exclusively for JSON-RPC messages.
- **Shared core**: The server uses the core file loaders and DuckDB query engine.
- **Thread-safe state**: `ServerState` uses `Arc<Mutex<>>` for safe concurrent access to open files.
- **Handle-based API**: Files are referenced by opaque handles (`file_1`, `file_2`, ...) rather than paths, enabling multiple open files and clean resource management.

---

## CLI Reference

```bash
# Start the MCP server (stdio transport)
thoth mcp serve

# List available tools
thoth mcp list-tools
```

### Environment Variables

| Variable | Description |
|----------|-------------|
| `RUST_LOG` | Set log level: `error`, `warn`, `info` (default), `debug`, `trace` |

```bash
# Run with debug logging (goes to stderr, won't interfere with JSON-RPC)
RUST_LOG=debug thoth mcp serve
```

---

## Usage Examples

The first two examples use `thoth-ui/tests/fixtures/ndjson/simple.ndjson` from the repository. Relative paths start at the MCP server’s working directory. Start the server from the repository root or pass the fixture’s absolute path to `open_file`.

### Example 1: Open a File and Read a Record

**You ask:**
> "Use thoth to open `thoth-ui/tests/fixtures/ndjson/simple.ndjson` and tell me what's in record 3"

**What the AI does:**

```text
→ Called open_file({ path: "thoth-ui/tests/fixtures/ndjson/simple.ndjson" })
← { file_type: "ndjson", handle: "file_1", path: "/full/path/to/simple.ndjson", record_count: 10 }

→ Called get_record({ handle: "file_1", index: 3 })
← { index: 3, record: "{\n  \"age\": 28,\n  \"id\": 4,\n  \"name\": \"Diana\"\n}" }
```

**AI responds:**

> Record 3 (zero-based index) contains a person named **Diana**, age 28, with id 4. The file contains 10 records total.

---

### Example 2: Full Data Exploration (Schema + Keys + Samples + Path Lookup)

**You ask:**
> "Use thoth to open `simple.ndjson`, then show me the schema, unique keys, 3 evenly-spaced samples, and the name in record 5"

**What the AI does** (calls tools in parallel for efficiency):

```text
→ Called open_file({ path: "thoth-ui/tests/fixtures/ndjson/simple.ndjson" })
← { file_type: "ndjson", handle: "file_1", record_count: 10 }

→ Called get_schema({ handle: "file_1" })
→ Called extract_keys({ handle: "file_1" })
→ Called sample_records({ handle: "file_1", count: 3, strategy: "even" })
→ Called get_value_at_path({ handle: "file_1", index: 5, path: "name" })

← get_schema:        { schema: { type: "object", properties: { age: { type: "number" },
                        id: { type: "number" }, name: { type: "string" } },
                        required: ["age", "id", "name"] }, records_sampled: 10 }

← extract_keys:      { keys: ["age", "id", "name"], records_sampled: 10 }

← sample_records:    { records: [
                        { index: 0, record: { id: 1, name: "Alice", age: 30 } },
                        { index: 4, record: { id: 5, name: "Eve",   age: 32 } },
                        { index: 9, record: { id: 10, name: "Jack", age: 41 } }
                      ], total_records: 10, strategy: "even" }

← get_value_at_path: { value: "\"Frank\"", value_type: "string", path: "name" }
```

**AI responds:**

> **Schema** — All 10 records share a consistent structure:
>
> | Field | Type   | Required |
> |-------|--------|----------|
> | id    | number | ✅       |
> | name  | string | ✅       |
> | age   | number | ✅       |
>
> **Unique Keys:** `age`, `id`, `name`
>
> **Evenly-Spaced Samples:**
>
> | Index | Record                               |
> |-------|--------------------------------------|
> | 0     | `{ id: 1, name: "Alice", age: 30 }`  |
> | 4     | `{ id: 5, name: "Eve", age: 32 }`    |
> | 9     | `{ id: 10, name: "Jack", age: 41 }` |
>
> **Value at `name` in record 5:** `"Frank"` (string)

---

### Example 3: Query failed events

Save these three lines as `logs.ndjson` in the server's working directory, or pass its absolute path to `open_file`.

```jsonl
{"id":1,"status":"ok"}
{"id":2,"status":"failed"}
{"id":3,"status":"failed"}
```

Send these `tools/call` parameters from an initialized MCP client. Open the file first.

```json
{"name":"open_file","arguments":{"path":"logs.ndjson"}}
```

Read `handle` and `alias` from the result. This example assumes `file_1` and `logs`. Substitute the values your server returned. To retrieve the failed event with the highest ID, run the following query.

```json
{"name":"query_file","arguments":{"handle":"file_1","sql":"SELECT id, status FROM logs WHERE status = 'failed' ORDER BY id DESC","max_rows":1}}
```

The result has `row_count` equal to 1 and `rows` equal to `[{"id":3,"status":"failed"}]`. Close the handle when finished.

```json
{"name":"close_file","arguments":{"handle":"file_1"}}
```

---

### Typical Workflow Patterns

**Explore an unknown dataset:**
1. `open_file` → learn the format and record count
2. `get_schema` → understand the structure
3. `extract_keys` → see all fields
4. `sample_records` (first + last) → see representative data

**Filter records with SQL:**
1. `open_file` → get the file handle and SQL alias
2. `query_file` → select matching rows from that alias with a `WHERE` clause
3. `close_file` → release the handle

**Analyze nested structures:**
1. `open_file` → open the file
2. `extract_keys` with `path: "user.address"` → discover nested fields
3. `get_value_at_path` with `path: "user.address.city"` → extract specific values

---

## Troubleshooting

### Server doesn't start

1. Verify the binary path: `which thoth` or use an absolute path
2. Test manually: `echo '{}' | thoth mcp serve 2>&1` — you should see logs on stderr

### Client doesn't see tools

1. Restart your AI client (MCP servers are loaded at session startup)
2. Check the config file syntax — it must be valid JSON
3. Compare `thoth mcp list-tools` for the configured binary with the client’s `tools/list` response.

### Query returns no rows

Check the result’s `error` field first. Try one row before adding a filter. If `open_file` returns the alias `order`, run `SELECT * FROM "order" LIMIT 1`. Enclose the alias in double quotes and double any embedded double quote. For example, `a"b` becomes `"a""b"` in SQL.

---

## Development

### Running Tests

```bash
# Run all MCP tests
cargo test -p thoth-core --lib mcp::

# Run all core tests
cargo test -p thoth-core
```

### Project Structure

```text
thoth-core/src/mcp/
├── mod.rs       # Module entry point
├── server.rs    # Async server startup, stdio transport wiring
├── state.rs     # ServerState — thread-safe file handle management
├── tools.rs     # Registered tool definitions + schema inference
└── tests.rs     # MCP state tests
```


