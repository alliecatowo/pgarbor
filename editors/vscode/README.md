# PGArbor for VS Code, Cursor, and Windsurf

Zero-runtime-dependency editor extension for [PGArbor](../../README.md) — a single-file, branch-native, PostgreSQL-compatible database.

## Features

- **Branch tree view** (`pgarbor.branches`): parent-child branch hierarchy with default (`*`), protected badge, head commit sequence (`seq`), retained byte size (when reported), and active `.pgabranch` marker.
- **Status bar & switcher**: parses `.pgabranch` (`pgabranch/1`) handles, shows `PGArbor: <branch>`, and switches branches via quick-pick (`pgarbor branch link --overwrite`).
- **Inline SQL CodeLens & runner**: detects SQL statements and migration hazards (`DROP TABLE`, `DROP COLUMN`, `TRUNCATE`, `ADD COLUMN ... NOT NULL` without `DEFAULT`, `ALTER COLUMN ... TYPE`, non-concurrent index DDL, unguarded `UPDATE`/`DELETE`), runs SQL via `pgarbor exec`, and renders escaped HTML tables and plain-text output.
- **Schema diff & DDL preview**: read-only `pgarbor-diff:` virtual documents for `branch diff` and `diff-sql`.
- **Migration safety check**: runs `pgarbor migrate check` on an ephemeral branch and displays hazards, schema changes, and row deltas.
- **MCP config setup**: generates or writes client MCP config for VS Code, Cursor, Windsurf, Claude, Codex, or all clients via `pgarbor mcp --setup`.

All CLI calls use `execFile` with `shell: false`. Run SQL sends the selection or editor contents over standard input, keeping queries out of process arguments. Migration checks read unsaved edits directly from the targeted open document, including CodeLens actions in another tab. Saved files still use their paths. SQL results and migration reports each reuse a panel. Output and errors may include data from your statements.

The extension requires a trusted workspace. Set `pgarbor.binaryPath` in machine settings if the CLI is outside PATH.

## Requirements

- VS Code `>= 1.85.0`, Cursor, or Windsurf.
- The `pgarbor` CLI binary on `PATH` (or set `pgarbor.binaryPath`).

## Installation

From a repository checkout with the CLI built, run `mise run editor-check` to compare a fresh TypeScript build with the shipped JavaScript and run the live extension tests.

This extension has zero runtime npm dependencies and ships pre-compiled CommonJS output in `out/` (rebuilt with `tsc -p ./tsconfig.json`).

### Extension Development Host

1. Open `editors/vscode` in VS Code, Cursor, or Windsurf.
2. Press `F5` (or launch `code --extensionDevelopmentPath=/path/to/pgarbor/editors/vscode`).

### Symlink into local extensions folder

```sh
# VS Code
ln -s /path/to/pgarbor/editors/vscode ~/.vscode/extensions/pgarbor-0.1.0

# Cursor
ln -s /path/to/pgarbor/editors/vscode ~/.cursor/extensions/pgarbor-0.1.0

# Windsurf
ln -s /path/to/pgarbor/editors/vscode ~/.codeium/windsurf/extensions/pgarbor-0.1.0
```

Reload the editor window after symlinking.

## Configuration

| Setting | Default | Description |
| --- | --- | --- |
| `pgarbor.binaryPath` | `"pgarbor"` | Path to the `pgarbor` CLI executable. |
| `pgarbor.dbPath` | `""` | Default `.pga` database path (absolute or relative to the workspace root). |

When `pgarbor.dbPath` is empty, the extension checks `.pgabranch` handles in the workspace and then the first `*.pga` file it finds.

## Commands

| Command | Title |
| --- | --- |
| `pgarbor.refresh` | Refresh Branches |
| `pgarbor.createBranch` | Create Branch |
| `pgarbor.switchBranch` | Switch Branch |
| `pgarbor.deleteBranch` | Delete Branch |
| `pgarbor.diffBranch` | Diff Branch Schema |
| `pgarbor.diffSql` | Preview Branch Diff SQL |
| `pgarbor.copyUrl` | Copy Branch Connection URL |
| `pgarbor.runSql` | Run SQL on Branch |
| `pgarbor.migrateCheck` | Check Migration Safety |
| `pgarbor.setupMcp` | Setup MCP Config |

## MCP Setup in VS Code / Cursor / Windsurf

Run **PGArbor: Setup MCP Config** (`pgarbor.setupMcp`) and pick:

- `vscode` (`.vscode/mcp.json`)
- `cursor` (`~/.cursor/mcp.json`)
- `windsurf` (`~/.codeium/windsurf/mcp_config.json`)
- `claude`, `codex`, or `all`

Choose **Preview** to inspect the generated JSON in an editor tab, or **Write Config** to invoke `pgarbor mcp --setup <client> --write`.

## Development & Tests

```sh
cd editors/vscode
npm run check   # tsc --noEmit (requires tsc on PATH)
npm run compile # rebuild out/ from src/
npm test        # node --test test/extension.test.mjs (offline)

# Include live roundtrip tests against a pgarbor binary:
PGARBOR_BIN=/path/to/pgarbor npm test
```
