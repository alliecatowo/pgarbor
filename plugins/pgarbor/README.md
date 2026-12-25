# PGArbor for Codex and Claude Code

Install Node 22.12+ and a current PGArbor CLI on PATH. From a trusted checkout use one disposable file. Only the host chooses the file. Queries run as the local CLI role and results are visible to your model provider. Keep sensitive data out of the fixture.

```sh
pgarbor init sample.pga
pgarbor exec sample.pga -c 'CREATE TABLE trees(id int PRIMARY KEY, stock int); INSERT INTO trees VALUES (1,8)'
export PGARBOR_AGENT_DB="$PWD/sample.pga"
```

Choose a host and launch it from this shell. GUI clients may need the same absolute path configured in their MCP server environment. Restart after changing files.

```sh
codex plugin marketplace add "$PWD"
codex plugin add pgarbor@pgarbor-tools
codex
```

```sh
claude plugin marketplace add .
claude plugin install pgarbor@pgarbor-tools
claude
```

For other stdio clients run `node /absolute/path/to/plugins/pgarbor/server.mjs` with the same environment. Set PGARBOR_BIN to an absolute CLI path if needed.

Try “List my branches and show stock for tree 1 on main.” The MCP skill uses branches, tables, schema_diff and query. Only read-only SQL is exposed. Calls are independent and limited to 10 seconds and 256 KiB of output. Close writers first. Branch names must start with an ASCII letter, digit or underscore and use letters, digits, underscores, dots, slashes or hyphens (128 characters maximum).

Try “Use the CLI skill to rehearse adding one unit to tree 1 on a new rehearsal branch. Verify main and stop before apply.” This requires separate shell access with write permissions. The MCP server cannot perform that workflow.

Run `node plugins/pgarbor/test.mjs` to exercise the stdio protocol against a temporary database. See [license terms](../../LICENSING.md).
