use serde_json::{json, Value};

pub(super) fn tool_definitions() -> Value {
    json!([
        {
            "name": "pgarbor_query",
            "description": "Execute SQL against a PGArbor branch and return columns and rows as JSON.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL statement(s) to execute." },
                    "branch": { "type": "string", "description": "Optional target branch name." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm a mutating SQL statement against a protected branch." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_schema",
            "description": "Inspect tables, views, indexes, and column types in a PGArbor branch.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "schema": { "type": "string", "description": "Optional schema name filter." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                }
            }
        },
        {
            "name": "pgarbor_explain",
            "description": "Return the EXPLAIN plan (optionally with ANALYZE) for a SQL query.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL query to explain." },
                    "analyze": { "type": "boolean", "description": "Run EXPLAIN (ANALYZE) when true." },
                    "branch": { "type": "string", "description": "Optional target branch name." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm EXPLAIN (ANALYZE) of mutating SQL against a protected branch." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_branch_list",
            "description": "List branches in the PGArbor database.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_deleted": { "type": "boolean", "description": "Include deleted retained branches." }
                }
            }
        },
        {
            "name": "pgarbor_branch_create",
            "description": "Create an instant zero-copy copy-on-write branch.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Name of the new branch." },
                    "from": { "type": "string", "description": "Optional source branch name." }
                },
                "required": ["name"]
            }
        },
        {
            "name": "pgarbor_branch_diff",
            "description": "Compare schema changes between two branches.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "description": "Base branch name." },
                    "to": { "type": "string", "description": "Target branch name." }
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "pgarbor_branch_reset",
            "description": "Reset a branch head to match another branch.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Branch to reset." },
                    "to": { "type": "string", "description": "Source branch to reset to." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm resetting a protected branch." }
                },
                "required": ["name", "to"]
            }
        },
        {
            "name": "pgarbor_vector_search",
            "description": "Run a read-only pgvector similarity search with optional WHERE filter, HNSW iterative scan mode, and hybrid BM25 + RRF lexical reranking.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "table": { "type": "string", "description": "Target table name (optionally schema-qualified as schema.table)." },
                    "vector_column": { "type": "string", "description": "Vector column name to search." },
                    "query_vector": { "type": "array", "items": { "type": "number" }, "description": "Query embedding vector as a JSON array of numbers." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum number of rows to return (default 10)." },
                    "metric": { "type": "string", "enum": ["l2", "cosine", "ip", "l1"], "description": "Distance metric: l2 (<->), cosine (<=>), ip (<#>), or l1 (<+>). Default cosine." },
                    "filter": { "type": "string", "description": "Optional read-only SQL WHERE predicate fragment." },
                    "iterative_scan": { "type": "string", "enum": ["off", "relaxed_order", "strict_order"], "description": "Optional hnsw.iterative_scan mode." },
                    "text_column": { "type": "string", "description": "Optional text or tsvector column for hybrid BM25 + RRF reranking." },
                    "text_query": { "type": "string", "description": "Optional lexical query paired with text_column for hybrid BM25 + RRF reranking." },
                    "branch": { "type": "string", "description": "Optional target branch name." }
                },
                "required": ["table", "vector_column", "query_vector"]
            }
        },
        {
            "name": "pgarbor_branch_ephemeral_query",
            "description": "Execute SQL or DDL on a unique scratch branch forked from a base branch, return query results and schema diff, and always delete the scratch branch before returning.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "SQL/DDL experiment to execute on the scratch branch." },
                    "from": { "type": "string", "description": "Optional base branch name (defaults to current default branch)." },
                    "diff": { "type": "boolean", "description": "Include schema diff between base and scratch branch (default true)." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_migration_dry_run",
            "description": "Fork an ephemeral branch, execute migration SQL, compute table/schema diff against the source branch, and unconditionally delete the ephemeral branch.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "Migration SQL to dry-run." },
                    "branch": { "type": "string", "description": "Optional source branch name (defaults to default branch)." }
                },
                "required": ["sql"]
            }
        },
        {
            "name": "pgarbor_branch_undo",
            "description": "Safely rewind a branch to a target timestamp/LSN/snapshot/branch or prior history point while saving a safety backup branch first.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Branch to rewind." },
                    "to": { "type": "string", "description": "Optional timestamp (with offset), LSN, snapshot label, or branch name to rewind to." },
                    "undo_backup": { "type": "string", "description": "Optional name for the safety backup branch storing the previous head." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm rewinding a protected branch." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_delete",
            "description": "Delete a non-default, non-protected branch cleanly (respects --read-only).",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Name of the branch to delete." },
                    "confirm_protected": { "type": "boolean", "description": "Explicitly confirm deleting a non-default protected branch." }
                },
                "required": ["branch"]
            }
        },
        {
            "name": "pgarbor_branch_status",
            "description": "Return rich status for one or all branches (head commit seq, parent, default/protected flags, expiry, page and diff summary).",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "Optional branch name; omit to return status for all active branches." }
                }
            }
        }
    ])
}
