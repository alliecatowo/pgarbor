import { execFile, spawn } from "node:child_process";

export interface BranchSpace {
  readonly pages: number;
  readonly exclusivePages: number;
  readonly bytes: number;
  readonly exclusiveBytes: number;
}

export interface BranchRecord {
  readonly name: string;
  readonly id: string;
  readonly parent: string | null;
  readonly isDefault: boolean;
  readonly isProtected: boolean;
  readonly state: "active" | "deleted" | string;
  readonly createdUnixMs: number;
  readonly updatedUnixMs: number;
  readonly headSeq: number;
  readonly snapshots: readonly string[];
  readonly space: BranchSpace | null;
  readonly served: boolean;
}

export interface BranchListReport {
  readonly dbPath: string;
  readonly branches: readonly BranchRecord[];
}

export interface DatabaseStatus {
  readonly path: string;
  readonly exists: boolean;
  readonly fileLen: number | null;
  readonly readable: boolean;
  readonly dbUuid: string | null;
  readonly formatVersion: number | null;
  readonly pageSize: number | null;
  readonly commitSeq: number | null;
  readonly defaultBranch: string | null;
  readonly branches: number | null;
  readonly deletedBranches: number | null;
  readonly heldByPid: number | null;
  readonly problems: readonly string[];
}

export interface SchemaChange {
  readonly kind: string;
  readonly objectType: string;
  readonly name: string;
  readonly details: readonly string[];
}

export interface BranchDiffReport {
  readonly branch: string;
  readonly against: string | null;
  readonly snapshot: string | null;
  readonly baseSeq: number;
  readonly headSeq: number;
  readonly schema: readonly SchemaChange[];
}

export interface DiffSqlReport {
  readonly branch: string;
  readonly against: string | null;
  readonly snapshot: string | null;
  readonly baseSeq: number;
  readonly headSeq: number;
  readonly sql: string;
  readonly statements: readonly string[];
}

export interface BranchUrlReport {
  readonly branch: string;
  readonly branchId: string;
  readonly host: string;
  readonly port: number;
  readonly url: string;
  readonly live: boolean;
}

export interface BranchLinkReport {
  readonly handlePath: string;
  readonly dbPath: string;
  readonly dbUuid: string;
  readonly branch: string;
  readonly branchId: string;
}

export interface BranchDeleteReport {
  readonly name: string;
  readonly id: string;
  readonly retained: boolean;
}

export interface ExecColumn {
  readonly name: string;
  readonly typeOid: number | null;
}

export interface ExecErrorDetail {
  readonly sqlstate: string | null;
  readonly message: string;
  readonly detail: string | null;
  readonly hint: string | null;
  readonly position: number | null;
}

export interface ExecStatementResult {
  readonly index: number;
  readonly sql: string;
  readonly tag: string | null;
  readonly columns: readonly ExecColumn[] | null;
  readonly rows: readonly (readonly unknown[])[] | null;
  readonly notices: readonly string[];
  readonly error: ExecErrorDetail | null;
}

export interface ExecReport {
  readonly branch: string;
  readonly statements: readonly ExecStatementResult[];
  readonly ok: boolean;
}

export interface MigrationHazard {
  readonly severity: string;
  readonly rule: string;
  readonly line: number;
  readonly message: string;
  readonly statement: string;
}

export interface TableRowDelta {
  readonly table: string;
  readonly before: number | null;
  readonly after: number | null;
  readonly delta: number | null;
}

export interface MigrateCheckReport {
  readonly sourceBranch: string;
  readonly scratchBranch: string;
  readonly scratchDeleted: boolean;
  readonly sqlOk: boolean;
  readonly strict: boolean;
  readonly failedStatementIndex: number | null;
  readonly failedStatement: string | null;
  readonly error: ExecErrorDetail | null;
  readonly hazards: readonly MigrationHazard[];
  readonly highHazards: number;
  readonly mediumHazards: number;
  readonly baseSeq: number | null;
  readonly headSeq: number | null;
  readonly schema: readonly SchemaChange[];
  readonly rowDeltas: readonly TableRowDelta[];
  readonly ok: boolean;
}

export type McpClient = "vscode" | "cursor" | "windsurf" | "claude" | "codex" | "all";

export const MCP_CLIENTS: readonly McpClient[] = [
  "vscode",
  "cursor",
  "windsurf",
  "claude",
  "codex",
  "all"
];

function utf8ByteLength(text: string): number {
  let bytes = 0;
  for (let i = 0; i < text.length; i += 1) {
    const code = text.charCodeAt(i);
    if (code < 0x80) {
      bytes += 1;
    } else if (code < 0x800) {
      bytes += 2;
    } else if (code >= 0xd800 && code <= 0xdbff && i + 1 < text.length && (text.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
      bytes += 4;
      i += 1;
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

export function shellQuote(arg: string): string {
  return /^[A-Za-z0-9_./:=+-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", "'\\''")}'`;
}

export interface McpSetupEntry {
  readonly client: string;
  readonly path: string;
  readonly format: string;
  readonly content: string;
  readonly written: boolean;
}

export interface McpSetupReport {
  readonly entries: readonly McpSetupEntry[];
}

export interface PgarborCliErrorDetails {
  readonly kind?: string;
  readonly exitCode?: number | null;
  readonly sqlstate?: string | null;
  readonly detail?: string | null;
  readonly hint?: string | null;
  readonly stderr?: string;
  readonly stdout?: string;
}

export class PgarborCliError extends Error {
  readonly kind: string;
  readonly exitCode: number | null;
  readonly sqlstate: string | null;
  readonly detail: string | null;
  readonly hint: string | null;
  readonly stderr: string;
  readonly stdout: string;

  constructor(message: string, details: PgarborCliErrorDetails = {}) {
    super(message);
    this.name = "PgarborCliError";
    this.kind = details.kind ?? "cli_error";
    this.exitCode = details.exitCode ?? null;
    this.sqlstate = details.sqlstate ?? null;
    this.detail = details.detail ?? null;
    this.hint = details.hint ?? null;
    this.stderr = details.stderr ?? "";
    this.stdout = details.stdout ?? "";
  }
}

export interface BranchListOptions {
  readonly all?: boolean;
  readonly space?: boolean;
}

export interface BranchCreateOptions {
  readonly from?: string;
  readonly snapshot?: string;
  readonly at?: string;
}

export interface BranchDeleteOptions {
  readonly purge?: boolean;
  readonly force?: boolean;
}

export interface DiffOptions {
  readonly against?: string;
  readonly snapshot?: string;
}

export interface BranchUrlOptions {
  readonly user?: string;
  readonly database?: string;
  readonly host?: string;
}

export interface BranchLinkOptions {
  readonly overwrite?: boolean;
  readonly absolute?: boolean;
}

export interface ExecSqlOptions {
  readonly branch?: string;
  readonly readOnly?: boolean;
  readonly format?: "json" | "table" | "csv";
  readonly scriptPath?: string;
}

export interface MigrateCheckOptions {
  readonly branch?: string;
  readonly strict?: boolean;
}

export interface McpSetupOptions {
  readonly branch?: string;
  readonly readOnly?: boolean;
  readonly write?: boolean;
}

function assertNonEmptySafe(value: string, label: string): string {
  if (typeof value !== "string" || value.length === 0) {
    throw new PgarborCliError(`${label} must be a non-empty string`, { kind: "invalid_argument" });
  }
  if (value.includes("\0")) {
    throw new PgarborCliError(`${label} must not contain NUL bytes`, { kind: "invalid_argument" });
  }
  return value;
}

function assertSafeString(value: string, label: string): string {
  if (typeof value !== "string") {
    throw new PgarborCliError(`${label} must be a string`, { kind: "invalid_argument" });
  }
  if (value.includes("\0")) {
    throw new PgarborCliError(`${label} must not contain NUL bytes`, { kind: "invalid_argument" });
  }
  return value;
}

function assertMcpClient(client: string): McpClient {
  if (!(MCP_CLIENTS as readonly string[]).includes(client)) {
    throw new PgarborCliError(`Unsupported MCP client "${client}"`, { kind: "invalid_argument" });
  }
  return client as McpClient;
}

export function buildStatusArgs(dbPath: string): string[] {
  return ["--json", "status", "--", assertNonEmptySafe(dbPath, "dbPath")];
}

export function buildBranchListArgs(dbPath: string, options: BranchListOptions = {}): string[] {
  const args = ["--json", "branch", "list", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.all) {
    args.push("--all");
  }
  if (options.space) {
    args.push("--space");
  }
  return args;
}

export function buildBranchCreateArgs(
  dbPath: string,
  name: string,
  options: BranchCreateOptions = {}
): string[] {
  const args = ["--json", "branch", "create", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.from) {
    args.push(`--from=${assertNonEmptySafe(options.from, "from")}`);
  }
  if (options.snapshot) {
    args.push(`--snapshot=${assertNonEmptySafe(options.snapshot, "snapshot")}`);
  }
  if (options.at) {
    args.push(`--at=${assertNonEmptySafe(options.at, "at")}`);
  }
  args.push("--", assertNonEmptySafe(name, "branch name"));
  return args;
}

export function buildBranchDeleteArgs(
  dbPath: string,
  name: string,
  options: BranchDeleteOptions = {}
): string[] {
  const args = [
    "--json",
    "branch",
    "delete",
    `--db=${assertNonEmptySafe(dbPath, "dbPath")}`,
    "--yes"
  ];
  if (options.purge) {
    args.push("--purge");
  }
  if (options.force) {
    args.push("--force");
  }
  args.push("--", assertNonEmptySafe(name, "branch name"));
  return args;
}

export function buildBranchDiffArgs(
  dbPath: string,
  name: string,
  options: DiffOptions = {}
): string[] {
  const args = ["--json", "branch", "diff", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.against) {
    args.push(`--against=${assertNonEmptySafe(options.against, "against")}`);
  }
  if (options.snapshot) {
    args.push(`--snapshot=${assertNonEmptySafe(options.snapshot, "snapshot")}`);
  }
  args.push("--", assertNonEmptySafe(name, "branch name"));
  return args;
}

export function buildDiffSqlArgs(
  dbPath: string,
  name: string,
  options: DiffOptions = {}
): string[] {
  const args = ["--json", "diff-sql", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.against) {
    args.push(`--against=${assertNonEmptySafe(options.against, "against")}`);
  }
  if (options.snapshot) {
    args.push(`--snapshot=${assertNonEmptySafe(options.snapshot, "snapshot")}`);
  }
  args.push("--", assertNonEmptySafe(name, "branch name"));
  return args;
}

export function buildBranchUrlArgs(
  dbPath: string,
  name: string,
  options: BranchUrlOptions = {}
): string[] {
  const args = ["--json", "branch", "url", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.user) {
    args.push(`--user=${assertNonEmptySafe(options.user, "user")}`);
  }
  if (options.database) {
    args.push(`--database=${assertNonEmptySafe(options.database, "database")}`);
  }
  if (options.host) {
    args.push(`--host=${assertNonEmptySafe(options.host, "host")}`);
  }
  args.push("--", assertNonEmptySafe(name, "branch name"));
  return args;
}

export function buildBranchLinkArgs(
  dbPath: string,
  branch: string,
  handlePath: string,
  options: BranchLinkOptions = {}
): string[] {
  const args = ["--json", "branch", "link", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.overwrite) {
    args.push("--overwrite");
  }
  if (options.absolute) {
    args.push("--absolute");
  }
  args.push(
    "--",
    assertNonEmptySafe(branch, "branch"),
    assertNonEmptySafe(handlePath, "handlePath")
  );
  return args;
}

export function buildExecArgs(
  dbPath: string,
  _sql: string,
  options: ExecSqlOptions = {}
): string[] {
  const args = [
    "--json",
    "exec",
    `--db=${assertNonEmptySafe(dbPath, "dbPath")}`,
    `--format=${options.format ?? "json"}`
  ];
  if (options.branch) {
    args.push(`--branch=${assertNonEmptySafe(options.branch, "branch")}`);
  }
  if (options.readOnly) {
    args.push("--read-only");
  }
  if (options.scriptPath) {
    args.push(`--script=${assertNonEmptySafe(options.scriptPath, "scriptPath")}`);
  } else {
    args.push("--command-stdin");
  }
  return args;
}

export function buildLspArgs(
  dbPath: string | null = null,
  branch: string | null = null
): string[] {
  const args = ["lsp"];
  if (dbPath && dbPath.trim().length > 0) {
    args.push(`--db=${assertNonEmptySafe(dbPath, "dbPath")}`);
    if (branch && branch.trim().length > 0) {
      args.push(`--branch=${assertNonEmptySafe(branch, "branch")}`);
    }
  }
  return args;
}

export function buildMigrateCheckArgs(
  dbPath: string,
  sqlFile: string,
  options: MigrateCheckOptions = {}
): string[] {
  const args = ["--json", "migrate", "check", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
  if (options.branch) {
    args.push(`--branch=${assertNonEmptySafe(options.branch, "branch")}`);
  }
  if (options.strict) {
    args.push("--strict");
  }
  args.push("--", assertNonEmptySafe(sqlFile, "sqlFile"));
  return args;
}

export function buildMcpSetupArgs(
  dbPath: string,
  client: McpClient,
  options: McpSetupOptions = {}
): string[] {
  const args = ["--json", "mcp", `--setup=${assertMcpClient(client)}`];
  if (options.branch) {
    args.push(`--branch=${assertNonEmptySafe(options.branch, "branch")}`);
  }
  if (options.readOnly) {
    args.push("--read-only");
  }
  if (options.write) {
    args.push("--write");
  }
  args.push("--", assertNonEmptySafe(dbPath, "dbPath"));
  return args;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asJsonObject(input: unknown, context: string): Record<string, unknown> {
  let value = input;
  if (typeof value === "string") {
    const rawText = value;
    try {
      value = JSON.parse(rawText);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      throw new PgarborCliError(`Invalid JSON from pgarbor ${context}: ${msg}`, {
        kind: "invalid_json",
        stdout: rawText
      });
    }
  }
  if (!isRecord(value)) {
    throw new PgarborCliError(`Expected JSON object from pgarbor ${context}`, {
      kind: "invalid_json"
    });
  }
  return value;
}

function reqString(obj: Record<string, unknown>, key: string, context: string): string {
  const val = obj[key];
  if (typeof val !== "string") {
    throw new PgarborCliError(`Missing string field "${key}" in ${context}`, {
      kind: "invalid_json"
    });
  }
  return val;
}

function optString(obj: Record<string, unknown>, key: string): string | null {
  const val = obj[key];
  return typeof val === "string" ? val : null;
}

function optNumber(obj: Record<string, unknown>, key: string): number | null {
  const val = obj[key];
  return typeof val === "number" && Number.isFinite(val) ? val : null;
}

function reqNumber(obj: Record<string, unknown>, key: string, context: string): number {
  const val = optNumber(obj, key);
  if (val === null) {
    throw new PgarborCliError(`Missing numeric field "${key}" in ${context}`, {
      kind: "invalid_json"
    });
  }
  return val;
}

function reqBool(obj: Record<string, unknown>, key: string, context: string): boolean {
  const val = obj[key];
  if (typeof val !== "boolean") {
    throw new PgarborCliError(`Missing boolean field "${key}" in ${context}`, {
      kind: "invalid_json"
    });
  }
  return val;
}

function parseStringArray(value: unknown): string[] {
  if (!Array.isArray(value)) {
    return [];
  }
  return value.filter((item): item is string => typeof item === "string");
}

function parseBranchSpace(value: unknown): BranchSpace | null {
  if (!isRecord(value)) {
    return null;
  }
  const pages = optNumber(value, "pages");
  const exclusivePages = optNumber(value, "exclusive_pages");
  const bytes = optNumber(value, "bytes");
  const exclusiveBytes = optNumber(value, "exclusive_bytes");
  if (pages === null || exclusivePages === null || bytes === null || exclusiveBytes === null) {
    return null;
  }
  return { pages, exclusivePages, bytes, exclusiveBytes };
}

function parseBranchRow(raw: unknown, context: string): BranchRecord {
  if (!isRecord(raw)) {
    throw new PgarborCliError(`Invalid branch entry in ${context}`, { kind: "invalid_json" });
  }
  const protectedFlag =
    typeof raw.protected === "boolean"
      ? raw.protected
      : typeof raw.is_protected === "boolean"
        ? raw.is_protected
        : false;
  return {
    name: reqString(raw, "name", context),
    id: reqString(raw, "id", context),
    parent: optString(raw, "parent"),
    isDefault: reqBool(raw, "is_default", context),
    isProtected: protectedFlag,
    state: typeof raw.state === "string" ? raw.state : "active",
    createdUnixMs: optNumber(raw, "created_unix_ms") ?? 0,
    updatedUnixMs: optNumber(raw, "updated_unix_ms") ?? 0,
    headSeq: optNumber(raw, "head_seq") ?? 0,
    snapshots: parseStringArray(raw.snapshots),
    space: parseBranchSpace(raw.space),
    served: raw.served === true
  };
}

function parseSchemaChanges(raw: unknown): SchemaChange[] {
  if (!Array.isArray(raw)) {
    return [];
  }
  const changes: SchemaChange[] = [];
  for (const item of raw) {
    if (!isRecord(item)) {
      continue;
    }
    changes.push({
      kind: typeof item.kind === "string" ? item.kind : "unknown",
      objectType: typeof item.object_type === "string" ? item.object_type : "object",
      name: typeof item.name === "string" ? item.name : "",
      details: parseStringArray(item.details)
    });
  }
  return changes;
}

function parseExecErrorDetail(raw: unknown): ExecErrorDetail | null {
  if (!isRecord(raw)) {
    return null;
  }
  const message = typeof raw.message === "string" ? raw.message : "Unknown SQL error";
  return {
    sqlstate: optString(raw, "sqlstate"),
    message,
    detail: optString(raw, "detail"),
    hint: optString(raw, "hint"),
    position: optNumber(raw, "position")
  };
}

export function parseCliError(
  stderr: string,
  stdout: string,
  fallbackMessage: string,
  exitCode: number | null = null
): PgarborCliError {
  for (const candidate of [stderr, stdout]) {
    const trimmed = candidate.trim();
    if (!trimmed.startsWith("{")) {
      continue;
    }
    try {
      const parsed: unknown = JSON.parse(trimmed);
      if (isRecord(parsed) && isRecord(parsed.error)) {
        const err = parsed.error;
        const message = typeof err.message === "string" ? err.message : fallbackMessage;
        return new PgarborCliError(message, {
          kind: typeof err.kind === "string" ? err.kind : "cli_error",
          exitCode: optNumber(err, "exit_code") ?? exitCode,
          sqlstate: optString(err, "sqlstate"),
          detail: optString(err, "detail"),
          hint: optString(err, "hint"),
          stderr,
          stdout
        });
      }
    } catch {
      // Not structured JSON; fall back to raw message below.
    }
  }
  const text = stderr.trim() || stdout.trim() || fallbackMessage;
  return new PgarborCliError(text, { kind: "cli_error", exitCode, stderr, stdout });
}

export function parseBranchList(input: unknown): BranchListReport {
  const obj = asJsonObject(input, "branch list");
  if (!Array.isArray(obj.branches)) {
    throw new PgarborCliError('Missing array field "branches" in branch list', {
      kind: "invalid_json"
    });
  }
  return {
    dbPath: typeof obj.db_path === "string" ? obj.db_path : "",
    branches: obj.branches.map((row) => parseBranchRow(row, "branch list"))
  };
}

export function parseBranchCreate(input: unknown): BranchRecord {
  const obj = asJsonObject(input, "branch create");
  return parseBranchRow(obj, "branch create");
}

export function parseBranchDelete(input: unknown): BranchDeleteReport {
  const obj = asJsonObject(input, "branch delete");
  return {
    name: reqString(obj, "name", "branch delete"),
    id: optString(obj, "id") ?? "",
    retained: obj.retained === true
  };
}

export function parseStatus(input: unknown): DatabaseStatus {
  const obj = asJsonObject(input, "status");
  const heldBy = isRecord(obj.held_by) ? optNumber(obj.held_by, "pid") : null;
  return {
    path: reqString(obj, "path", "status"),
    exists: reqBool(obj, "exists", "status"),
    fileLen: optNumber(obj, "file_len"),
    readable: reqBool(obj, "readable", "status"),
    dbUuid: optString(obj, "db_uuid"),
    formatVersion: optNumber(obj, "format_version"),
    pageSize: optNumber(obj, "page_size"),
    commitSeq: optNumber(obj, "commit_seq"),
    defaultBranch: optString(obj, "default_branch"),
    branches: optNumber(obj, "branches"),
    deletedBranches: optNumber(obj, "deleted_branches"),
    heldByPid: heldBy,
    problems: parseStringArray(obj.problems)
  };
}

export function parseBranchDiff(input: unknown): BranchDiffReport {
  const obj = asJsonObject(input, "branch diff");
  return {
    branch: reqString(obj, "branch", "branch diff"),
    against: optString(obj, "against"),
    snapshot: optString(obj, "snapshot"),
    baseSeq: reqNumber(obj, "base_seq", "branch diff"),
    headSeq: reqNumber(obj, "head_seq", "branch diff"),
    schema: parseSchemaChanges(obj.schema)
  };
}

export function parseDiffSql(input: unknown): DiffSqlReport {
  const obj = asJsonObject(input, "diff-sql");
  return {
    branch: reqString(obj, "branch", "diff-sql"),
    against: optString(obj, "against"),
    snapshot: optString(obj, "snapshot"),
    baseSeq: reqNumber(obj, "base_seq", "diff-sql"),
    headSeq: reqNumber(obj, "head_seq", "diff-sql"),
    sql: typeof obj.sql === "string" ? obj.sql : "",
    statements: parseStringArray(obj.statements)
  };
}

export function parseBranchUrl(input: unknown): BranchUrlReport {
  const obj = asJsonObject(input, "branch url");
  return {
    branch: reqString(obj, "branch", "branch url"),
    branchId: optString(obj, "branch_id") ?? "",
    host: optString(obj, "host") ?? "",
    port: optNumber(obj, "port") ?? 0,
    url: reqString(obj, "url", "branch url"),
    live: obj.live === true
  };
}

export function parseBranchLink(input: unknown): BranchLinkReport {
  const obj = asJsonObject(input, "branch link");
  return {
    handlePath: reqString(obj, "handle_path", "branch link"),
    dbPath: reqString(obj, "db_path", "branch link"),
    dbUuid: optString(obj, "db_uuid") ?? "",
    branch: reqString(obj, "branch", "branch link"),
    branchId: optString(obj, "branch_id") ?? ""
  };
}

export function parseExecResult(input: unknown): ExecReport {
  const obj = asJsonObject(input, "exec");
  if (!Array.isArray(obj.statements)) {
    throw new PgarborCliError('Missing array field "statements" in exec result', {
      kind: "invalid_json"
    });
  }
  const statements: ExecStatementResult[] = obj.statements.map((raw, idx) => {
    if (!isRecord(raw)) {
      throw new PgarborCliError(`Invalid statement entry at index ${idx} in exec result`, {
        kind: "invalid_json"
      });
    }
    const columns: ExecColumn[] | null = Array.isArray(raw.columns)
      ? raw.columns
          .filter((col): col is Record<string, unknown> => isRecord(col))
          .map((col) => ({
            name: typeof col.name === "string" ? col.name : "",
            typeOid: optNumber(col, "type_oid")
          }))
      : null;
    const rows: unknown[][] | null = Array.isArray(raw.rows)
      ? raw.rows.map((row) => (Array.isArray(row) ? row : [row]))
      : null;
    return {
      index: optNumber(raw, "index") ?? idx + 1,
      sql: typeof raw.sql === "string" ? raw.sql : "",
      tag: optString(raw, "tag"),
      columns,
      rows,
      notices: parseStringArray(raw.notices),
      error: parseExecErrorDetail(raw.error)
    };
  });
  return {
    branch: reqString(obj, "branch", "exec"),
    statements,
    ok: obj.ok === true
  };
}

export function parseMigrateCheck(input: unknown): MigrateCheckReport {
  const obj = asJsonObject(input, "migrate check");
  const hazards: MigrationHazard[] = Array.isArray(obj.hazards)
    ? obj.hazards
        .filter((item): item is Record<string, unknown> => isRecord(item))
        .map((item) => ({
          severity: typeof item.severity === "string" ? item.severity : "info",
          rule: typeof item.rule === "string" ? item.rule : "unknown",
          line: optNumber(item, "line") ?? 0,
          message: typeof item.message === "string" ? item.message : "",
          statement: typeof item.statement === "string" ? item.statement : ""
        }))
    : [];
  const rowDeltas: TableRowDelta[] = Array.isArray(obj.row_deltas)
    ? obj.row_deltas
        .filter((item): item is Record<string, unknown> => isRecord(item))
        .map((item) => ({
          table: typeof item.table === "string" ? item.table : "",
          before: optNumber(item, "before"),
          after: optNumber(item, "after"),
          delta: optNumber(item, "delta")
        }))
    : [];
  return {
    sourceBranch: reqString(obj, "source_branch", "migrate check"),
    scratchBranch: optString(obj, "scratch_branch") ?? "",
    scratchDeleted: obj.scratch_deleted === true,
    sqlOk: reqBool(obj, "sql_ok", "migrate check"),
    strict: obj.strict === true,
    failedStatementIndex: optNumber(obj, "failed_statement_index"),
    failedStatement: optString(obj, "failed_statement"),
    error: parseExecErrorDetail(obj.error),
    hazards,
    highHazards: optNumber(obj, "high_hazards") ?? 0,
    mediumHazards: optNumber(obj, "medium_hazards") ?? 0,
    baseSeq: optNumber(obj, "base_seq"),
    headSeq: optNumber(obj, "head_seq"),
    schema: parseSchemaChanges(obj.schema),
    rowDeltas,
    ok: reqBool(obj, "ok", "migrate check")
  };
}

function parseMcpEntry(raw: Record<string, unknown>): McpSetupEntry {
  return {
    client: reqString(raw, "client", "mcp --setup"),
    path: optString(raw, "path") ?? "",
    format: optString(raw, "format") ?? "json",
    content: typeof raw.content === "string" ? raw.content : "",
    written: raw.written === true
  };
}

export function parseMcpSetup(input: unknown): McpSetupReport {
  let value = input;
  if (typeof value === "string") {
    const rawText = value;
    try {
      value = JSON.parse(rawText);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      throw new PgarborCliError(`Invalid JSON from pgarbor mcp --setup: ${msg}`, {
        kind: "invalid_json",
        stdout: rawText
      });
    }
  }
  if (Array.isArray(value)) {
    return {
      entries: value.filter((item): item is Record<string, unknown> => isRecord(item)).map(parseMcpEntry)
    };
  }
  if (isRecord(value)) {
    if (Array.isArray(value.clients)) {
      return {
        entries: value.clients
          .filter((item): item is Record<string, unknown> => isRecord(item))
          .map(parseMcpEntry)
      };
    }
    if (typeof value.client === "string") {
      return { entries: [parseMcpEntry(value)] };
    }
    // `pgarbor --json mcp --setup all` returns `{ "<client>": { path, format, content }, ... }`.
    const keyedEntries: McpSetupEntry[] = [];
    for (const [key, entry] of Object.entries(value)) {
      if (isRecord(entry) && typeof entry.content === "string") {
        keyedEntries.push(parseMcpEntry({ ...entry, client: key }));
      }
    }
    if (keyedEntries.length > 0) {
      return { entries: keyedEntries };
    }
    return { entries: [parseMcpEntry(value)] };
  }
  throw new PgarborCliError("Expected JSON object or array from pgarbor mcp --setup", {
    kind: "invalid_json"
  });
}

export interface PgarborCliOptions {
  readonly binaryPath?: string;
  readonly cwd?: string;
  readonly timeoutMs?: number;
  readonly maxBufferBytes?: number;
  readonly env?: Record<string, string | undefined>;
}

export interface RawExecResult {
  readonly stdout: string;
  readonly stderr: string;
  readonly exitCode: number | null;
}

const DEFAULT_TIMEOUT_MS = 30_000;
const DEFAULT_MAX_BUFFER_BYTES = 16 * 1024 * 1024;

export class PgarborCli {
  private binaryPath: string;
  private readonly cwd?: string;
  private readonly timeoutMs: number;
  private readonly maxBufferBytes: number;
  private readonly env?: Record<string, string | undefined>;

  constructor(options: PgarborCliOptions = {}) {
    this.binaryPath = assertNonEmptySafe(options.binaryPath ?? "pgarbor", "binaryPath");
    this.cwd = options.cwd;
    this.timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
    this.maxBufferBytes = options.maxBufferBytes ?? DEFAULT_MAX_BUFFER_BYTES;
    this.env = options.env;
  }

  setBinaryPath(binaryPath: string): void {
    this.binaryPath = assertNonEmptySafe(binaryPath, "binaryPath");
  }

  getBinaryPath(): string {
    return this.binaryPath;
  }

  runRaw(args: readonly string[], allowNonZero = false, stdinText?: string): Promise<RawExecResult> {
    for (const arg of args) {
      assertSafeString(arg, "cli arg");
    }
    if (stdinText !== undefined) {
      return new Promise((resolve, reject) => {
        let settled = false;
        let stdout = "";
        let stderr = "";
        let totalBytes = 0;
        let timedOut = false;
        let overflowed = false;
        let killTimer: { unref?: () => void } | undefined;
        const child = spawn(this.binaryPath, args, {
          cwd: this.cwd,
          env: this.env,
          shell: false,
          windowsHide: true,
          stdio: ["pipe", "pipe", "pipe"]
        });
        const proc = child as unknown as {
          kill(signal?: string): boolean;
          exitCode: number | null;
          signalCode: string | null;
        };
        const terminateChild = (): void => {
          try {
            proc.kill("SIGTERM");
          } catch {
            // Process may already have exited.
          }
          if (!killTimer) {
            const handle = setTimeout(() => {
              if (proc.exitCode === null && proc.signalCode === null) {
                try {
                  proc.kill("SIGKILL");
                } catch {
                  // Ignore exit races.
                }
              }
            }, 250) as unknown as { unref?: () => void };
            handle.unref?.();
            killTimer = handle;
          }
        };
        const cleanupTimers = (): void => {
          clearTimeout(timer);
          if (killTimer) {
            clearTimeout(killTimer as unknown as ReturnType<typeof setTimeout>);
            killTimer = undefined;
          }
        };
        const finishError = (err: PgarborCliError): void => {
          if (settled) {
            return;
          }
          settled = true;
          cleanupTimers();
          reject(err);
        };
        const timer = setTimeout(() => {
          timedOut = true;
          terminateChild();
        }, this.timeoutMs);
        child.stdout?.setEncoding("utf8");
        child.stderr?.setEncoding("utf8");
        child.stdout?.on("data", (chunk: string) => {
          if (overflowed) {
            return;
          }
          stdout += chunk;
          totalBytes += utf8ByteLength(chunk);
          if (totalBytes > this.maxBufferBytes) {
            overflowed = true;
            terminateChild();
          }
        });
        child.stderr?.on("data", (chunk: string) => {
          if (overflowed) {
            return;
          }
          stderr += chunk;
          totalBytes += utf8ByteLength(chunk);
          if (totalBytes > this.maxBufferBytes) {
            overflowed = true;
            terminateChild();
          }
        });
        child.stdin?.on("error", () => {
          // Child may exit before reading all stdin; surface its actual exit status on close.
        });
        child.on("error", (error) => {
          finishError(parseCliError(stderr, stdout, error.message, null));
        });
        child.on("close", (code) => {
          if (settled) {
            return;
          }
          settled = true;
          cleanupTimers();
          if (timedOut) {
            reject(
              new PgarborCliError(`pgarbor timed out after ${this.timeoutMs}ms`, {
                kind: "timeout",
                exitCode: code,
                stderr,
                stdout
              })
            );
            return;
          }
          if (overflowed) {
            reject(
              new PgarborCliError("pgarbor output exceeded maxBuffer", {
                kind: "max_buffer",
                exitCode: code,
                stderr,
                stdout
              })
            );
            return;
          }
          if (code !== 0 && !allowNonZero) {
            reject(parseCliError(stderr, stdout, `pgarbor exited with code ${String(code)}`, code));
            return;
          }
          resolve({ stdout, stderr, exitCode: code });
        });
        child.stdin?.write(stdinText);
        child.stdin?.end();
      });
    }
    return new Promise((resolve, reject) => {
      execFile(
        this.binaryPath,
        args,
        {
          cwd: this.cwd,
          env: this.env,
          encoding: "utf8",
          timeout: this.timeoutMs,
          killSignal: "SIGKILL",
          maxBuffer: this.maxBufferBytes,
          shell: false,
          windowsHide: true
        } as Parameters<typeof execFile>[2],
        (error, stdout, stderr) => {
          const exitCode = typeof error?.code === "number" ? error.code : error ? null : 0;
          if (error && !allowNonZero) {
            reject(parseCliError(stderr, stdout, error.message, exitCode));
            return;
          }
          resolve({ stdout, stderr, exitCode });
        }
      );
    });
  }

  async status(dbPath: string): Promise<DatabaseStatus> {
    const res = await this.runRaw(buildStatusArgs(dbPath));
    return parseStatus(res.stdout);
  }

  async branchList(dbPath: string, options: BranchListOptions = {}): Promise<BranchListReport> {
    const res = await this.runRaw(buildBranchListArgs(dbPath, options));
    return parseBranchList(res.stdout);
  }

  async branchCreate(
    dbPath: string,
    name: string,
    options: BranchCreateOptions = {}
  ): Promise<BranchRecord> {
    const res = await this.runRaw(buildBranchCreateArgs(dbPath, name, options));
    return parseBranchCreate(res.stdout);
  }

  async branchDelete(
    dbPath: string,
    name: string,
    options: BranchDeleteOptions = {}
  ): Promise<BranchDeleteReport> {
    const res = await this.runRaw(buildBranchDeleteArgs(dbPath, name, options));
    return parseBranchDelete(res.stdout);
  }

  async branchDiff(
    dbPath: string,
    name: string,
    options: DiffOptions = {}
  ): Promise<BranchDiffReport> {
    const res = await this.runRaw(buildBranchDiffArgs(dbPath, name, options));
    return parseBranchDiff(res.stdout);
  }

  async diffSql(dbPath: string, name: string, options: DiffOptions = {}): Promise<DiffSqlReport> {
    const res = await this.runRaw(buildDiffSqlArgs(dbPath, name, options));
    return parseDiffSql(res.stdout);
  }

  async branchUrl(
    dbPath: string,
    name: string,
    options: BranchUrlOptions = {}
  ): Promise<BranchUrlReport> {
    const res = await this.runRaw(buildBranchUrlArgs(dbPath, name, options));
    return parseBranchUrl(res.stdout);
  }

  async branchLink(
    dbPath: string,
    branch: string,
    handlePath: string,
    options: BranchLinkOptions = {}
  ): Promise<BranchLinkReport> {
    const res = await this.runRaw(buildBranchLinkArgs(dbPath, branch, handlePath, options));
    return parseBranchLink(res.stdout);
  }

  async execSql(
    dbPath: string,
    sql: string,
    options: ExecSqlOptions = {}
  ): Promise<ExecReport> {
    const stdinText = options.scriptPath ? undefined : assertSafeString(sql, "sql");
    // `pgarbor exec --json` still prints a structured JSON report when a statement fails.
    const res = await this.runRaw(buildExecArgs(dbPath, sql, options), true, stdinText);
    const trimmed = res.stdout.trim();
    if (trimmed.startsWith("{")) {
      const parsed = asJsonObject(trimmed, "exec");
      if (Array.isArray(parsed.statements)) {
        return parseExecResult(parsed);
      }
    }
    if (res.exitCode !== 0) {
      throw parseCliError(res.stderr, res.stdout, "pgarbor exec failed", res.exitCode);
    }
    return parseExecResult(res.stdout);
  }

  async migrateCheck(
    dbPath: string,
    sqlFile: string,
    options: MigrateCheckOptions = {}
  ): Promise<MigrateCheckReport> {
    // `pgarbor migrate check --json` prints its full JSON report even when hazards/SQL fail.
    const res = await this.runRaw(buildMigrateCheckArgs(dbPath, sqlFile, options), true);
    const trimmed = res.stdout.trim();
    if (trimmed.startsWith("{")) {
      const parsed = asJsonObject(trimmed, "migrate check");
      if (typeof parsed.source_branch === "string") {
        return parseMigrateCheck(parsed);
      }
    }
    if (res.exitCode !== 0) {
      throw parseCliError(res.stderr, res.stdout, "pgarbor migrate check failed", res.exitCode);
    }
    return parseMigrateCheck(res.stdout);
  }

  async setupMcp(
    dbPath: string,
    client: McpClient,
    options: McpSetupOptions = {}
  ): Promise<McpSetupReport> {
    const res = await this.runRaw(buildMcpSetupArgs(dbPath, client, options));
    return parseMcpSetup(res.stdout);
  }
}
