import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  buildBranchCreateArgs,
  buildBranchDeleteArgs,
  buildBranchDiffArgs,
  buildBranchLinkArgs,
  buildBranchListArgs,
  buildBranchUrlArgs,
  buildDiffSqlArgs,
  buildExecArgs,
  buildLspArgs,
  buildMcpSetupArgs,
  buildMigrateCheckArgs,
  buildStatusArgs,
  parseBranchList,
  parseCliError,
  parseMcpSetup,
  parseMigrateCheck,
  parseStatus,
  PgarborCli,
  PgarborCliError,
  shellQuote
} from "../out/pgarborCli.js";
import { buildBranchTree, formatBranchNodeDisplay } from "../out/branchTree.js";
import {
  buildBranchQuickPickItems,
  formatStatusBarText,
  parsePgabranchContent,
  PgabranchParseError
} from "../out/statusBar.js";
import {
  detectSqlCodeLenses,
  escapeHtml,
  formatExecResultsAsHtml,
  formatExecResultsAsText,
  formatMigrateCheckAsHtml,
  splitSqlStatements
} from "../out/sqlRunner.js";
import {
  buildDiffUriParts,
  formatBranchDiffText,
  formatDiffSqlText,
  parseDiffUriParts
} from "../out/diffView.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const extRoot = path.resolve(__dirname, "..");

const EXPECTED_COMMANDS = [
  "pgarbor.refresh",
  "pgarbor.createBranch",
  "pgarbor.switchBranch",
  "pgarbor.deleteBranch",
  "pgarbor.diffBranch",
  "pgarbor.diffSql",
  "pgarbor.copyUrl",
  "pgarbor.runSql",
  "pgarbor.migrateCheck",
  "pgarbor.setupMcp",
  "pgarbor.showLspCommand"
];

test("package.json manifest is valid with zero runtime dependencies", () => {
  const pkg = JSON.parse(fs.readFileSync(path.join(extRoot, "package.json"), "utf8"));

  assert.equal(pkg.name, "pgarbor");
  assert.equal(pkg.displayName, "PGArbor");
  assert.equal(pkg.engines?.vscode, ">=1.85.0");
  assert.ok(Array.isArray(pkg.activationEvents));
  assert.ok(pkg.activationEvents.includes("onView:pgarbor.branches"));
  assert.ok(pkg.activationEvents.includes("onLanguage:sql"));
  assert.ok(
    pkg.activationEvents.some((ev) => ev.includes(".pgabranch")),
    "expected .pgabranch activationEvent"
  );
  assert.equal(pkg.main, "./out/extension.js");
  assert.ok(fs.existsSync(path.join(extRoot, pkg.main)), "compiled main entry must exist");
  assert.equal(pkg.scripts?.test, "node --test test/extension.test.mjs");

  // Zero runtime npm dependencies.
  assert.equal(Object.keys(pkg.dependencies ?? {}).length, 0);

  // Activity bar container and branches view.
  const containers = pkg.contributes?.viewsContainers?.activitybar ?? [];
  assert.ok(containers.some((c) => c.id === "pgarbor"));
  for (const c of containers) {
    if (typeof c.icon === "string") {
      assert.ok(fs.existsSync(path.join(extRoot, c.icon)), `missing icon ${c.icon}`);
    }
  }
  const views = pkg.contributes?.views?.pgarbor ?? [];
  assert.ok(views.some((v) => v.id === "pgarbor.branches"));

  // Configuration properties.
  const configProps = pkg.contributes?.configuration?.properties ?? {};
  assert.equal(configProps["pgarbor.binaryPath"]?.default, "pgarbor");
  assert.ok("pgarbor.dbPath" in configProps);
  assert.equal(configProps["pgarbor.lsp.enabled"]?.default, true);

  // Commands and menu integrity.
  const declared = new Set((pkg.contributes?.commands ?? []).map((c) => c.command));
  for (const cmd of EXPECTED_COMMANDS) {
    assert.ok(declared.has(cmd), `missing declared command ${cmd}`);
  }
  assert.equal(declared.size, EXPECTED_COMMANDS.length);

  const menus = pkg.contributes?.menus ?? {};
  for (const [menuName, entries] of Object.entries(menus)) {
    assert.ok(Array.isArray(entries), `menu ${menuName} must be an array`);
    for (const entry of entries) {
      assert.ok(
        declared.has(entry.command),
        `menu ${menuName} references undeclared command "${entry.command}"`
      );
      if (typeof entry.when === "string" && entry.when.includes("view == ")) {
        const match = /view == ([A-Za-z0-9._-]+)/.exec(entry.when);
        if (match) {
          assert.ok(
            views.some((v) => v.id === match[1]),
            `menu ${menuName} references unknown view "${match[1]}"`
          );
        }
      }
    }
  }
});

test("CLI arg builders produce safe argv arrays without shell interpolation", () => {
  const nasty = "feat; touch /tmp/should-not-exist $(whoami) `id` | cat";

  assert.deepEqual(buildStatusArgs("app.pga"), ["--json", "status", "--", "app.pga"]);
  assert.deepEqual(buildBranchListArgs("app.pga", { all: true, space: true }), [
    "--json",
    "branch",
    "list",
    "--db=app.pga",
    "--all",
    "--space"
  ]);
  assert.deepEqual(buildBranchCreateArgs("app.pga", nasty, { from: "main" }), [
    "--json",
    "branch",
    "create",
    "--db=app.pga",
    "--from=main",
    "--",
    nasty
  ]);
  assert.deepEqual(buildBranchDeleteArgs("app.pga", nasty, { purge: true, force: true }), [
    "--json",
    "branch",
    "delete",
    "--db=app.pga",
    "--yes",
    "--purge",
    "--force",
    "--",
    nasty
  ]);
  assert.deepEqual(buildBranchDiffArgs("app.pga", nasty, { against: "main" }), [
    "--json",
    "branch",
    "diff",
    "--db=app.pga",
    "--against=main",
    "--",
    nasty
  ]);
  assert.deepEqual(buildDiffSqlArgs("app.pga", nasty, { snapshot: "s1" }), [
    "--json",
    "diff-sql",
    "--db=app.pga",
    "--snapshot=s1",
    "--",
    nasty
  ]);
  assert.deepEqual(
    buildBranchUrlArgs("app.pga", nasty, { user: "app", database: "mydb", host: "127.0.0.1" }),
    [
      "--json",
      "branch",
      "url",
      "--db=app.pga",
      "--user=app",
      "--database=mydb",
      "--host=127.0.0.1",
      "--",
      nasty
    ]
  );
  assert.deepEqual(buildBranchLinkArgs("app.pga", "main", ".pgabranch", { overwrite: true }), [
    "--json",
    "branch",
    "link",
    "--db=app.pga",
    "--overwrite",
    "--",
    "main",
    ".pgabranch"
  ]);
  assert.deepEqual(buildExecArgs("app.pga", "-- comment\nSELECT 1;", { branch: "main", readOnly: true }), [
    "--json",
    "exec",
    "--db=app.pga",
    "--format=json",
    "--branch=main",
    "--read-only",
    "--command-stdin"
  ]);
  assert.deepEqual(buildLspArgs(), ["lsp"]);
  assert.deepEqual(buildLspArgs("app.pga", "main"), ["lsp", "--db=app.pga", "--branch=main"]);
  assert.deepEqual(buildMigrateCheckArgs("app.pga", "mig.sql", { branch: "main", strict: true }), [
    "--json",
    "migrate",
    "check",
    "--db=app.pga",
    "--branch=main",
    "--strict",
    "--",
    "mig.sql"
  ]);
  assert.deepEqual(buildMcpSetupArgs("app.pga", "cursor", { branch: "main", write: true }), [
    "--json",
    "mcp",
    "--setup=cursor",
    "--branch=main",
    "--write",
    "--",
    "app.pga"
  ]);

  assert.throws(() => buildBranchCreateArgs("app.pga", "bad\0name"), PgarborCliError);
  assert.throws(() => buildBranchListArgs(""), PgarborCliError);
  assert.throws(() => buildMcpSetupArgs("app.pga", "invalid-client"), PgarborCliError);
});

test("PgarborCli runs via execFile without invoking a shell", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pgarbor-vscode-exec-"));
  try {
    const marker = path.join(dir, "pwned");
    const stub = path.join(dir, "fake-pgarbor.js");
    fs.writeFileSync(
      stub,
      [
        "#!/usr/bin/env node",
        'console.log(JSON.stringify({ db_path: "x", branches: [], argv: process.argv.slice(2) }));'
      ].join("\n"),
      "utf8"
    );
    fs.chmodSync(stub, 0o755);

    const cli = new PgarborCli({ binaryPath: stub });
    const injection = `main; touch ${marker}; $(touch ${marker})`;
    const res = await cli.runRaw(buildBranchCreateArgs("app.pga", injection));
    const parsed = JSON.parse(res.stdout);
    assert.equal(parsed.argv.at(-1), injection);
    assert.equal(fs.existsSync(marker), false, "shell injection must never execute");

    // execSql pipes SQL over stdin with --command-stdin instead of passing it on argv.
    const stdinStub = path.join(dir, "fake-pgarbor-stdin.mjs");
    fs.writeFileSync(
      stdinStub,
      [
        `#!${process.execPath}`,
        "let body = '';",
        "process.stdin.setEncoding('utf8');",
        "process.stdin.on('data', (c) => { body += c; });",
        "process.stdin.on('end', () => {",
        "  process.stdout.write(JSON.stringify({ branch: 'main', ok: true, statements: [{ sql: body, tag: 'SELECT 1', columns: [], rows: [], notices: [] }] }));",
        "  if (process.argv.some((a) => a.startsWith('--command='))) process.exit(2);",
        "  if (!process.argv.includes('--command-stdin')) process.exit(3);",
        "});"
      ].join("\n"),
      "utf8"
    );
    fs.chmodSync(stdinStub, 0o755);
    const stdinCli = new PgarborCli({ binaryPath: stdinStub });
    const secretSql = "SELECT 'super-secret-token';";
    const execReport = await stdinCli.execSql("app.pga", secretSql, { branch: "main" });
    assert.equal(execReport.ok, true);
    assert.equal(execReport.statements[0].sql, secretSql);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("JSON parsers validate branch list, status, migrate check, mcp setup, and errors", () => {
  const branches = parseBranchList(
    JSON.stringify({
      db_path: "/tmp/app.pga",
      branches: [
        {
          name: "main",
          id: "id-main",
          parent: null,
          is_default: true,
          protected: true,
          state: "active",
          created_unix_ms: 100,
          updated_unix_ms: 200,
          head_seq: 12,
          snapshots: ["v1"],
          space: { pages: 4, exclusive_pages: 1, bytes: 32768, exclusive_bytes: 8192 },
          served: true
        }
      ]
    })
  );
  assert.equal(branches.branches.length, 1);
  assert.equal(branches.branches[0].isDefault, true);
  assert.equal(branches.branches[0].isProtected, true);
  assert.equal(branches.branches[0].served, true);
  assert.equal(branches.branches[0].space?.exclusiveBytes, 8192);

  const status = parseStatus(
    JSON.stringify({
      path: "/tmp/app.pga",
      exists: true,
      file_len: 40960,
      readable: true,
      db_uuid: "uuid-1",
      format_version: 1,
      page_size: 8192,
      commit_seq: 12,
      default_branch: "main",
      branches: 2,
      deleted_branches: 1,
      held_by: { pid: 4242 },
      problems: []
    })
  );
  assert.equal(status.readable, true);
  assert.equal(status.heldByPid, 4242);
  assert.equal(status.deletedBranches, 1);

  const migrate = parseMigrateCheck(
    JSON.stringify({
      source_branch: "main",
      scratch_branch: "__scratch",
      scratch_deleted: true,
      sql_ok: false,
      strict: false,
      failed_statement_index: 1,
      failed_statement: "ALTER TABLE users ADD COLUMN age int NOT NULL",
      error: { sqlstate: "23502", message: "null values", detail: null, hint: null, position: null },
      hazards: [
        {
          severity: "high",
          rule: "add_column_not_null_no_default",
          line: 1,
          message: "fails on populated tables",
          statement: "ADD COLUMN age int NOT NULL"
        }
      ],
      high_hazards: 1,
      medium_hazards: 0,
      base_seq: 6,
      head_seq: 9,
      schema: [],
      row_deltas: [{ table: "public.users", before: 1, after: 1, delta: 0 }],
      ok: false
    })
  );
  assert.equal(migrate.ok, false);
  assert.equal(migrate.highHazards, 1);
  assert.equal(migrate.error?.sqlstate, "23502");
  assert.equal(migrate.rowDeltas[0].table, "public.users");

  const mcpSingle = parseMcpSetup(
    JSON.stringify({
      client: "vscode",
      path: "/repo/.vscode/mcp.json",
      format: "json",
      content: "{}"
    })
  );
  assert.equal(mcpSingle.entries.length, 1);
  assert.equal(mcpSingle.entries[0].client, "vscode");

  const err = parseCliError(
    JSON.stringify({
      error: {
        kind: "not_found",
        exit_code: 5,
        sqlstate: null,
        message: "branch has no listener port",
        detail: null,
        hint: "start serve"
      }
    }),
    "",
    "fallback",
    5
  );
  assert.equal(err.kind, "not_found");
  assert.equal(err.exitCode, 5);
  assert.equal(err.hint, "start serve");

  assert.throws(() => parseBranchList("not-json"), PgarborCliError);
  assert.throws(() => parseStatus("{}"), PgarborCliError);
  assert.throws(() => parseMigrateCheck('{"ok": true}'), PgarborCliError);
});

test("buildBranchTree handles hierarchy, default, protected, active, orphans, cycles, and deleted", () => {
  const mk = (overrides) => ({
    name: "b",
    id: overrides.name,
    parent: null,
    isDefault: false,
    isProtected: false,
    state: "active",
    createdUnixMs: 0,
    updatedUnixMs: 0,
    headSeq: 1,
    snapshots: [],
    space: null,
    served: false,
    ...overrides
  });

  const branches = [
    mk({ name: "feature/child", parent: "feature/parent", headSeq: 9 }),
    mk({ name: "feature/parent", parent: "main", headSeq: 7 }),
    mk({ name: "main", parent: null, isDefault: true, isProtected: true, headSeq: 5 }),
    mk({ name: "orphan", parent: "ghost-parent", headSeq: 3 }),
    mk({ name: "cyc-a", parent: "cyc-b", headSeq: 4 }),
    mk({ name: "cyc-b", parent: "cyc-a", headSeq: 4 }),
    mk({ name: "self-cyc", parent: "self-cyc", headSeq: 2 }),
    mk({ name: "gone", parent: "main", state: "deleted", headSeq: 1 })
  ];

  const tree = buildBranchTree(branches, { activeBranch: "feature/child" });
  const flatten = (nodes) => nodes.flatMap((n) => [n, ...flatten(n.children)]);
  const all = flatten(tree);

  // Deleted excluded by default; all 7 active nodes present exactly once.
  assert.equal(all.length, 7);
  assert.equal(new Set(all.map((n) => n.branch.name)).size, 7);

  // Default root is first.
  assert.equal(tree[0].branch.name, "main");
  const mainDisplay = formatBranchNodeDisplay(tree[0]);
  assert.ok(mainDisplay.label.includes("*"));
  assert.ok(mainDisplay.description.includes("protected"));
  assert.equal(mainDisplay.contextValue, "pgarbor.branch.default.protected");

  // Parent -> child nesting.
  assert.equal(tree[0].children[0].branch.name, "feature/parent");
  const child = tree[0].children[0].children[0];
  assert.equal(child.branch.name, "feature/child");
  assert.equal(child.isActive, true);
  assert.equal(child.depth, 2);
  const childDisplay = formatBranchNodeDisplay(child);
  assert.ok(childDisplay.label.startsWith("● "));
  assert.ok(childDisplay.description.includes("active"));
  assert.ok(childDisplay.description.includes("seq 9"));
  assert.equal(childDisplay.contextValue, "pgarbor.branch");

  // Orphan promoted to root with flag.
  const orphan = tree.find((n) => n.branch.name === "orphan");
  assert.ok(orphan);
  assert.equal(orphan.isOrphan, true);
  assert.ok(formatBranchNodeDisplay(orphan).description.includes("orphan"));

  // Cycles terminate and are marked.
  const cycA = all.find((n) => n.branch.name === "cyc-a");
  const cycB = all.find((n) => n.branch.name === "cyc-b");
  const selfCyc = all.find((n) => n.branch.name === "self-cyc");
  assert.equal(cycA?.inCycle, true);
  assert.equal(cycB?.inCycle, true);
  assert.equal(selfCyc?.inCycle, true);

  // Deleted included when requested.
  const withDeleted = flatten(buildBranchTree(branches, { includeDeleted: true }));
  assert.equal(withDeleted.length, 8);
  const gone = withDeleted.find((n) => n.branch.name === "gone");
  assert.equal(formatBranchNodeDisplay(gone).contextValue, "pgarbor.branch.deleted");

  // QuickPick items order active first, then default.
  const picks = buildBranchQuickPickItems(branches, "feature/child");
  assert.equal(picks[0].branchName, "feature/child");
  assert.equal(picks[1].branchName, "main");
  assert.equal(formatStatusBarText("feature/child"), "$(git-branch) PGArbor: feature/child");
  assert.equal(formatStatusBarText(null), "$(git-branch) PGArbor: (no branch)");
});

test(".pgabranch parser parses valid handles and rejects invalid input", () => {
  const valid = JSON.stringify({
    format: "pgabranch/1",
    db_uuid: "368e08d3-7f6b-4b7c-9871-f1ddc3567dbf",
    branch_id: "3c7ffb0c-9ec2-44d9-aaed-61b423c923b2",
    branch_name_hint: "feature/login",
    db_path_hint: "app.pga",
    created_unix_ms: 1798506538272,
    crc32c: "f7ed63b8"
  });
  const parsed = parsePgabranchContent(valid, "/repo/subdir/.pgabranch");
  assert.equal(parsed.branchNameHint, "feature/login");
  assert.equal(parsed.resolvedDbPath, "/repo/subdir/app.pga");
  assert.equal(parsed.crc32c, "f7ed63b8");

  assert.throws(() => parsePgabranchContent(""), PgabranchParseError);
  assert.throws(() => parsePgabranchContent("{"), PgabranchParseError);
  assert.throws(
    () => parsePgabranchContent(JSON.stringify({ format: "pgabranch/2", branch_name_hint: "a", db_path_hint: "b" })),
    PgabranchParseError
  );
  assert.throws(
    () => parsePgabranchContent(JSON.stringify({ format: "pgabranch/1", branch_name_hint: "", db_path_hint: "b" })),
    PgabranchParseError
  );
  assert.throws(
    () => parsePgabranchContent(JSON.stringify({ format: "pgabranch/1", branch_name_hint: "a\0b", db_path_hint: "b" })),
    PgabranchParseError
  );
});

test("SQL splitter and CodeLens detector identify statements, hazards, and ignore literals/comments", () => {
  const sql = [
    "-- DROP TABLE should_not_match;",
    "/* CREATE TABLE also_ignored (id int); */",
    "CREATE TABLE users (id int primary key, note text DEFAULT 'DROP TABLE literal;');",
    "ALTER TABLE users ADD COLUMN email text NOT NULL;",
    "ALTER TABLE users ADD COLUMN price numeric(10, 2) NOT NULL;",
    "ALTER TABLE users ADD COLUMN role text NOT NULL DEFAULT 'member';",
    "ALTER TABLE users DROP COLUMN legacy;",
    "DROP TABLE old_sessions;",
    "CREATE INDEX idx_users_email ON users (email);",
    "CREATE INDEX CONCURRENTLY idx_users_role ON users (role);",
    "SELECT $$a; b; DROP TABLE inside_dollar;$$ AS txt;"
  ].join("\n");

  const spans = splitSqlStatements(sql);
  assert.equal(spans.length, 9);
  assert.equal(spans[0].startLine, 2);

  const lenses = detectSqlCodeLenses(sql);
  const runLenses = lenses.filter((l) => l.commandId === "pgarbor.runSql");
  assert.deepEqual(
    runLenses.map((l) => l.kind),
    [
      "CREATE TABLE",
      "ALTER TABLE",
      "ALTER TABLE",
      "ALTER TABLE",
      "ALTER TABLE",
      "DROP TABLE",
      "CREATE INDEX",
      "CREATE INDEX",
      "SELECT"
    ]
  );

  // Hazards detected accurately.
  assert.equal(runLenses[0].hazards.length, 0); // CREATE TABLE with 'DROP TABLE' literal
  assert.ok(runLenses[1].hazards.some((h) => h.rule === "add_column_not_null_no_default"));
  assert.ok(runLenses[2].hazards.some((h) => h.rule === "add_column_not_null_no_default"));
  assert.equal(runLenses[3].hazards.length, 0); // has DEFAULT
  assert.ok(runLenses[4].hazards.some((h) => h.rule === "drop_column"));
  assert.ok(runLenses[5].hazards.some((h) => h.rule === "drop_table"));
  assert.ok(runLenses[6].hazards.some((h) => h.rule === "create_index_non_concurrent"));
  assert.equal(runLenses[7].hazards.length, 0); // CONCURRENTLY
  assert.equal(runLenses[8].hazards.length, 0); // dollar-quoted literal

  const hazardLenses = lenses.filter((l) => l.commandId === "pgarbor.migrateCheck");
  assert.equal(hazardLenses.length, 5);

  // XSS-safe HTML formatting & text formatting.
  const xssPayload = '<script>alert("xss")</script>';
  const execReport = {
    branch: "main",
    ok: true,
    statements: [
      {
        index: 1,
        sql: "SELECT 1",
        tag: "SELECT 1",
        columns: [{ name: "msg", typeOid: 25 }],
        rows: [[xssPayload], [null]],
        notices: [],
        error: null
      }
    ]
  };
  const html = formatExecResultsAsHtml(execReport);
  assert.ok(html.includes("default-src 'none'"));
  assert.equal(html.includes("<script>"), false);
  assert.ok(html.includes(escapeHtml(xssPayload)));
  const text = formatExecResultsAsText(execReport);
  assert.ok(text.includes("NULL"));
  assert.ok(text.includes("(2 rows)"));

  const migHtml = formatMigrateCheckAsHtml({
    sourceBranch: "main",
    scratchBranch: "__s",
    scratchDeleted: true,
    sqlOk: false,
    strict: false,
    failedStatementIndex: 1,
    failedStatement: xssPayload,
    error: { sqlstate: "42000", message: xssPayload, detail: null, hint: null, position: null },
    hazards: [],
    highHazards: 0,
    mediumHazards: 0,
    baseSeq: 1,
    headSeq: 2,
    schema: [],
    rowDeltas: [],
    ok: false
  });
  assert.equal(migHtml.includes("<script>"), false);
});

test("diff URI encoding/decoding and formatters round-trip branch names cleanly", () => {
  const target = {
    kind: "sql",
    dbPath: "/repo/app.pga",
    branch: "feature/a b?c",
    against: "main",
    snapshot: null
  };
  const parts = buildDiffUriParts(target);
  assert.ok(parts.path.startsWith("/sql/"));
  assert.ok(parts.path.endsWith(".sql"));
  const decoded = parseDiffUriParts(parts.path, parts.query);
  assert.deepEqual(decoded, target);
  assert.equal(parseDiffUriParts("/schema/x.txt", ""), null);

  const schemaText = formatBranchDiffText({
    branch: "feat",
    against: null,
    snapshot: null,
    baseSeq: 1,
    headSeq: 2,
    schema: [{ kind: "added", objectType: "table", name: "public.t", details: ["col id"] }]
  });
  assert.ok(schemaText.includes("+ [table] public.t"));
  assert.ok(schemaText.includes("col id"));

  const sqlText = formatDiffSqlText({
    branch: "feat",
    against: "main",
    snapshot: null,
    baseSeq: 1,
    headSeq: 2,
    sql: "",
    statements: ["CREATE TABLE public.t (id int);"]
  });
  assert.ok(sqlText.includes("CREATE TABLE public.t (id int);"));
});

const liveBin = process.env.PGARBOR_BIN;

test(
  "live roundtrip against PGARBOR_BIN",
  { skip: !liveBin ? "PGARBOR_BIN not set" : false },
  async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pgarbor-vscode-live-"));
    const dbPath = path.join(dir, "app.pga");
    const handlePath = path.join(dir, ".pgabranch");
    const migFailPath = path.join(dir, "fail.sql");
    const migOkPath = path.join(dir, "ok.sql");
    const cli = new PgarborCli({ binaryPath: liveBin });

    try {
      await cli.runRaw(["--json", "init", "--", dbPath]);

      const st = await cli.status(dbPath);
      assert.equal(st.exists, true);
      assert.equal(st.readable, true);
      assert.equal(st.defaultBranch, "main");

      const createTable = await cli.execSql(
        dbPath,
        "-- leading comment\nCREATE TABLE users (id int primary key, name text); INSERT INTO users VALUES (1, 'alice') RETURNING *;"
      );
      assert.equal(createTable.ok, true);
      assert.equal(createTable.statements.length, 2);
      assert.equal(createTable.statements[1].rows?.[0]?.[1], "alice");

      const created = await cli.branchCreate(dbPath, "feature/vscode", { from: "main" });
      assert.equal(created.name, "feature/vscode");
      assert.equal(created.parent, "main");

      await cli.execSql(
        dbPath,
        "ALTER TABLE users ADD COLUMN email text; CREATE TABLE notes (id int primary key);",
        { branch: "feature/vscode" }
      );

      const list = await cli.branchList(dbPath, { space: true });
      const tree = buildBranchTree(list.branches, { activeBranch: "feature/vscode" });
      assert.equal(tree[0].branch.name, "main");
      assert.equal(tree[0].children[0].branch.name, "feature/vscode");
      assert.equal(tree[0].children[0].isActive, true);

      const linked = await cli.branchLink(dbPath, "feature/vscode", handlePath, { overwrite: true });
      assert.equal(linked.branch, "feature/vscode");
      const parsedHandle = parsePgabranchContent(fs.readFileSync(handlePath, "utf8"), handlePath);
      assert.equal(parsedHandle.branchNameHint, "feature/vscode");
      assert.equal(parsedHandle.resolvedDbPath, dbPath);

      const diff = await cli.branchDiff(dbPath, "feature/vscode");
      assert.ok(diff.schema.some((s) => s.name === "public.notes"));

      const diffSql = await cli.diffSql(dbPath, "feature/vscode");
      assert.ok(diffSql.sql.includes("CREATE TABLE public.notes"));
      assert.ok(diffSql.sql.includes("ALTER TABLE public.users ADD COLUMN email text;"));

      fs.writeFileSync(
        migFailPath,
        "ALTER TABLE users ADD COLUMN age int NOT NULL;\nDROP TABLE IF EXISTS old_tmp;\n",
        "utf8"
      );
      const migFail = await cli.migrateCheck(dbPath, migFailPath, { branch: "main" });
      assert.equal(migFail.ok, false);
      assert.equal(migFail.scratchDeleted, true);
      assert.ok(migFail.highHazards >= 2);

      fs.writeFileSync(migOkPath, "CREATE TABLE audit (id int primary key, body text);\n", "utf8");
      const migOk = await cli.migrateCheck(dbPath, migOkPath, { branch: "main" });
      assert.equal(migOk.ok, true);
      assert.equal(migOk.scratchDeleted, true);
      assert.ok(migOk.schema.some((s) => s.name === "public.audit"));

      for (const client of ["vscode", "cursor", "windsurf"]) {
        const mcp = await cli.setupMcp(dbPath, client);
        assert.equal(mcp.entries.length, 1);
        assert.equal(mcp.entries[0].client, client);
        assert.ok(mcp.entries[0].content.includes(dbPath));
      }
      const mcpAll = await cli.setupMcp(dbPath, "all");
      assert.ok(mcpAll.entries.length >= 3);
      assert.ok(mcpAll.entries.some((e) => e.client === "vscode"));
      assert.ok(mcpAll.entries.some((e) => e.client === "cursor"));
      assert.ok(mcpAll.entries.some((e) => e.client === "windsurf"));

      // Without a live listener, branch url returns a structured CLI error.
      await assert.rejects(
        () => cli.branchUrl(dbPath, "feature/vscode"),
        (err) => err instanceof PgarborCliError && err.kind === "not_found"
      );

      const deleted = await cli.branchDelete(dbPath, "feature/vscode");
      assert.equal(deleted.name, "feature/vscode");
      assert.equal(deleted.retained, true);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
);

test("shellQuote, E'...' escapes, UTF-8 byte buffer limit, and SIGKILL timeout escalation", async () => {
  assert.equal(shellQuote("pgarbor"), "pgarbor");
  assert.equal(shellQuote("/path with space/a'b.pga"), "'/path with space/a'\\''b.pga'");

  const spans = splitSqlStatements("SELECT E'it\\'s; fine'; SELECT 2;");
  assert.equal(spans.length, 2);
  const lenses = detectSqlCodeLenses("SELECT E'it\\'s DROP TABLE users';");
  assert.equal(lenses.length, 1);
  assert.equal(lenses[0].hazards.length, 0);

  // Standard single-quoted string continuation across newline (with optional comment).
  const contSql = "SELECT 'a'\n-- continued\n'b; DROP TABLE users'; SELECT 2;";
  const contSpans = splitSqlStatements(contSql);
  assert.equal(contSpans.length, 2);
  assert.ok(contSpans[0].sql.includes("DROP TABLE users"));
  const contLenses = detectSqlCodeLenses(contSql);
  assert.equal(contLenses.length, 2);
  assert.equal(contLenses[0].hazards.length, 0);
  assert.equal(contLenses[1].hazards.length, 0);

  // UTF-8 byte counting: 4-byte emoji exceeds maxBufferBytes=12 even though .length is 8 UTF-16 units.
  const cliBuf = new PgarborCli({
    binaryPath: process.execPath,
    maxBufferBytes: 12,
    timeoutMs: 3000
  });
  await assert.rejects(
    () => cliBuf.runRaw(["-e", "process.stdout.write('😀😀😀😀')"], false, ""),
    (err) => err instanceof PgarborCliError && /maxBuffer/.test(err.message)
  );

  // Child ignoring SIGTERM must be killed by SIGKILL escalation on timeout.
  const cliKill = new PgarborCli({
    binaryPath: process.execPath,
    timeoutMs: 200
  });
  const start = Date.now();
  await assert.rejects(
    () => cliKill.runRaw(["-e", "process.on('SIGTERM', () => {}); setInterval(() => {}, 1000);"], false, ""),
    (err) => err instanceof PgarborCliError && /timed out/.test(err.message)
  );
  assert.ok(Date.now() - start < 2000, "SIGKILL escalation should terminate hung child quickly");
});
