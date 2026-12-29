"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.PgarborCli = exports.PgarborCliError = exports.MCP_CLIENTS = void 0;
exports.shellQuote = shellQuote;
exports.buildStatusArgs = buildStatusArgs;
exports.buildBranchListArgs = buildBranchListArgs;
exports.buildBranchCreateArgs = buildBranchCreateArgs;
exports.buildBranchDeleteArgs = buildBranchDeleteArgs;
exports.buildBranchDiffArgs = buildBranchDiffArgs;
exports.buildDiffSqlArgs = buildDiffSqlArgs;
exports.buildBranchUrlArgs = buildBranchUrlArgs;
exports.buildBranchLinkArgs = buildBranchLinkArgs;
exports.buildExecArgs = buildExecArgs;
exports.buildLspArgs = buildLspArgs;
exports.buildMigrateCheckArgs = buildMigrateCheckArgs;
exports.buildMcpSetupArgs = buildMcpSetupArgs;
exports.parseCliError = parseCliError;
exports.parseBranchList = parseBranchList;
exports.parseBranchCreate = parseBranchCreate;
exports.parseBranchDelete = parseBranchDelete;
exports.parseStatus = parseStatus;
exports.parseBranchDiff = parseBranchDiff;
exports.parseDiffSql = parseDiffSql;
exports.parseBranchUrl = parseBranchUrl;
exports.parseBranchLink = parseBranchLink;
exports.parseExecResult = parseExecResult;
exports.parseMigrateCheck = parseMigrateCheck;
exports.parseMcpSetup = parseMcpSetup;
const node_child_process_1 = require("node:child_process");
exports.MCP_CLIENTS = [
    "vscode",
    "cursor",
    "windsurf",
    "claude",
    "codex",
    "all"
];
function utf8ByteLength(text) {
    let bytes = 0;
    for (let i = 0; i < text.length; i += 1) {
        const code = text.charCodeAt(i);
        if (code < 0x80) {
            bytes += 1;
        }
        else if (code < 0x800) {
            bytes += 2;
        }
        else if (code >= 0xd800 && code <= 0xdbff && i + 1 < text.length && (text.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
            bytes += 4;
            i += 1;
        }
        else {
            bytes += 3;
        }
    }
    return bytes;
}
function shellQuote(arg) {
    return /^[A-Za-z0-9_./:=+-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", "'\\''")}'`;
}
class PgarborCliError extends Error {
    kind;
    exitCode;
    sqlstate;
    detail;
    hint;
    stderr;
    stdout;
    constructor(message, details = {}) {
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
exports.PgarborCliError = PgarborCliError;
function assertNonEmptySafe(value, label) {
    if (typeof value !== "string" || value.length === 0) {
        throw new PgarborCliError(`${label} must be a non-empty string`, { kind: "invalid_argument" });
    }
    if (value.includes("\0")) {
        throw new PgarborCliError(`${label} must not contain NUL bytes`, { kind: "invalid_argument" });
    }
    return value;
}
function assertSafeString(value, label) {
    if (typeof value !== "string") {
        throw new PgarborCliError(`${label} must be a string`, { kind: "invalid_argument" });
    }
    if (value.includes("\0")) {
        throw new PgarborCliError(`${label} must not contain NUL bytes`, { kind: "invalid_argument" });
    }
    return value;
}
function assertMcpClient(client) {
    if (!exports.MCP_CLIENTS.includes(client)) {
        throw new PgarborCliError(`Unsupported MCP client "${client}"`, { kind: "invalid_argument" });
    }
    return client;
}
function buildStatusArgs(dbPath) {
    return ["--json", "status", "--", assertNonEmptySafe(dbPath, "dbPath")];
}
function buildBranchListArgs(dbPath, options = {}) {
    const args = ["--json", "branch", "list", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
    if (options.all) {
        args.push("--all");
    }
    if (options.space) {
        args.push("--space");
    }
    return args;
}
function buildBranchCreateArgs(dbPath, name, options = {}) {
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
function buildBranchDeleteArgs(dbPath, name, options = {}) {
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
function buildBranchDiffArgs(dbPath, name, options = {}) {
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
function buildDiffSqlArgs(dbPath, name, options = {}) {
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
function buildBranchUrlArgs(dbPath, name, options = {}) {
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
function buildBranchLinkArgs(dbPath, branch, handlePath, options = {}) {
    const args = ["--json", "branch", "link", `--db=${assertNonEmptySafe(dbPath, "dbPath")}`];
    if (options.overwrite) {
        args.push("--overwrite");
    }
    if (options.absolute) {
        args.push("--absolute");
    }
    args.push("--", assertNonEmptySafe(branch, "branch"), assertNonEmptySafe(handlePath, "handlePath"));
    return args;
}
function buildExecArgs(dbPath, _sql, options = {}) {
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
    }
    else {
        args.push("--command-stdin");
    }
    return args;
}
function buildLspArgs(dbPath = null, branch = null) {
    const args = ["lsp"];
    if (dbPath && dbPath.trim().length > 0) {
        args.push(`--db=${assertNonEmptySafe(dbPath, "dbPath")}`);
        if (branch && branch.trim().length > 0) {
            args.push(`--branch=${assertNonEmptySafe(branch, "branch")}`);
        }
    }
    return args;
}
function buildMigrateCheckArgs(dbPath, sqlFile, options = {}) {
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
function buildMcpSetupArgs(dbPath, client, options = {}) {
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
function isRecord(value) {
    return typeof value === "object" && value !== null && !Array.isArray(value);
}
function asJsonObject(input, context) {
    let value = input;
    if (typeof value === "string") {
        const rawText = value;
        try {
            value = JSON.parse(rawText);
        }
        catch (err) {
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
function reqString(obj, key, context) {
    const val = obj[key];
    if (typeof val !== "string") {
        throw new PgarborCliError(`Missing string field "${key}" in ${context}`, {
            kind: "invalid_json"
        });
    }
    return val;
}
function optString(obj, key) {
    const val = obj[key];
    return typeof val === "string" ? val : null;
}
function optNumber(obj, key) {
    const val = obj[key];
    return typeof val === "number" && Number.isFinite(val) ? val : null;
}
function reqNumber(obj, key, context) {
    const val = optNumber(obj, key);
    if (val === null) {
        throw new PgarborCliError(`Missing numeric field "${key}" in ${context}`, {
            kind: "invalid_json"
        });
    }
    return val;
}
function reqBool(obj, key, context) {
    const val = obj[key];
    if (typeof val !== "boolean") {
        throw new PgarborCliError(`Missing boolean field "${key}" in ${context}`, {
            kind: "invalid_json"
        });
    }
    return val;
}
function parseStringArray(value) {
    if (!Array.isArray(value)) {
        return [];
    }
    return value.filter((item) => typeof item === "string");
}
function parseBranchSpace(value) {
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
function parseBranchRow(raw, context) {
    if (!isRecord(raw)) {
        throw new PgarborCliError(`Invalid branch entry in ${context}`, { kind: "invalid_json" });
    }
    const protectedFlag = typeof raw.protected === "boolean"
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
function parseSchemaChanges(raw) {
    if (!Array.isArray(raw)) {
        return [];
    }
    const changes = [];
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
function parseExecErrorDetail(raw) {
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
function parseCliError(stderr, stdout, fallbackMessage, exitCode = null) {
    for (const candidate of [stderr, stdout]) {
        const trimmed = candidate.trim();
        if (!trimmed.startsWith("{")) {
            continue;
        }
        try {
            const parsed = JSON.parse(trimmed);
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
        }
        catch {
            // Not structured JSON; fall back to raw message below.
        }
    }
    const text = stderr.trim() || stdout.trim() || fallbackMessage;
    return new PgarborCliError(text, { kind: "cli_error", exitCode, stderr, stdout });
}
function parseBranchList(input) {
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
function parseBranchCreate(input) {
    const obj = asJsonObject(input, "branch create");
    return parseBranchRow(obj, "branch create");
}
function parseBranchDelete(input) {
    const obj = asJsonObject(input, "branch delete");
    return {
        name: reqString(obj, "name", "branch delete"),
        id: optString(obj, "id") ?? "",
        retained: obj.retained === true
    };
}
function parseStatus(input) {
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
function parseBranchDiff(input) {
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
function parseDiffSql(input) {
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
function parseBranchUrl(input) {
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
function parseBranchLink(input) {
    const obj = asJsonObject(input, "branch link");
    return {
        handlePath: reqString(obj, "handle_path", "branch link"),
        dbPath: reqString(obj, "db_path", "branch link"),
        dbUuid: optString(obj, "db_uuid") ?? "",
        branch: reqString(obj, "branch", "branch link"),
        branchId: optString(obj, "branch_id") ?? ""
    };
}
function parseExecResult(input) {
    const obj = asJsonObject(input, "exec");
    if (!Array.isArray(obj.statements)) {
        throw new PgarborCliError('Missing array field "statements" in exec result', {
            kind: "invalid_json"
        });
    }
    const statements = obj.statements.map((raw, idx) => {
        if (!isRecord(raw)) {
            throw new PgarborCliError(`Invalid statement entry at index ${idx} in exec result`, {
                kind: "invalid_json"
            });
        }
        const columns = Array.isArray(raw.columns)
            ? raw.columns
                .filter((col) => isRecord(col))
                .map((col) => ({
                name: typeof col.name === "string" ? col.name : "",
                typeOid: optNumber(col, "type_oid")
            }))
            : null;
        const rows = Array.isArray(raw.rows)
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
function parseMigrateCheck(input) {
    const obj = asJsonObject(input, "migrate check");
    const hazards = Array.isArray(obj.hazards)
        ? obj.hazards
            .filter((item) => isRecord(item))
            .map((item) => ({
            severity: typeof item.severity === "string" ? item.severity : "info",
            rule: typeof item.rule === "string" ? item.rule : "unknown",
            line: optNumber(item, "line") ?? 0,
            message: typeof item.message === "string" ? item.message : "",
            statement: typeof item.statement === "string" ? item.statement : ""
        }))
        : [];
    const rowDeltas = Array.isArray(obj.row_deltas)
        ? obj.row_deltas
            .filter((item) => isRecord(item))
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
function parseMcpEntry(raw) {
    return {
        client: reqString(raw, "client", "mcp --setup"),
        path: optString(raw, "path") ?? "",
        format: optString(raw, "format") ?? "json",
        content: typeof raw.content === "string" ? raw.content : "",
        written: raw.written === true
    };
}
function parseMcpSetup(input) {
    let value = input;
    if (typeof value === "string") {
        const rawText = value;
        try {
            value = JSON.parse(rawText);
        }
        catch (err) {
            const msg = err instanceof Error ? err.message : String(err);
            throw new PgarborCliError(`Invalid JSON from pgarbor mcp --setup: ${msg}`, {
                kind: "invalid_json",
                stdout: rawText
            });
        }
    }
    if (Array.isArray(value)) {
        return {
            entries: value.filter((item) => isRecord(item)).map(parseMcpEntry)
        };
    }
    if (isRecord(value)) {
        if (Array.isArray(value.clients)) {
            return {
                entries: value.clients
                    .filter((item) => isRecord(item))
                    .map(parseMcpEntry)
            };
        }
        if (typeof value.client === "string") {
            return { entries: [parseMcpEntry(value)] };
        }
        // `pgarbor --json mcp --setup all` returns `{ "<client>": { path, format, content }, ... }`.
        const keyedEntries = [];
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
const DEFAULT_TIMEOUT_MS = 30_000;
const DEFAULT_MAX_BUFFER_BYTES = 16 * 1024 * 1024;
class PgarborCli {
    binaryPath;
    cwd;
    timeoutMs;
    maxBufferBytes;
    env;
    constructor(options = {}) {
        this.binaryPath = assertNonEmptySafe(options.binaryPath ?? "pgarbor", "binaryPath");
        this.cwd = options.cwd;
        this.timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
        this.maxBufferBytes = options.maxBufferBytes ?? DEFAULT_MAX_BUFFER_BYTES;
        this.env = options.env;
    }
    setBinaryPath(binaryPath) {
        this.binaryPath = assertNonEmptySafe(binaryPath, "binaryPath");
    }
    getBinaryPath() {
        return this.binaryPath;
    }
    runRaw(args, allowNonZero = false, stdinText) {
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
                let killTimer;
                const child = (0, node_child_process_1.spawn)(this.binaryPath, args, {
                    cwd: this.cwd,
                    env: this.env,
                    shell: false,
                    windowsHide: true,
                    stdio: ["pipe", "pipe", "pipe"]
                });
                const proc = child;
                const terminateChild = () => {
                    try {
                        proc.kill("SIGTERM");
                    }
                    catch {
                        // Process may already have exited.
                    }
                    if (!killTimer) {
                        const handle = setTimeout(() => {
                            if (proc.exitCode === null && proc.signalCode === null) {
                                try {
                                    proc.kill("SIGKILL");
                                }
                                catch {
                                    // Ignore exit races.
                                }
                            }
                        }, 250);
                        handle.unref?.();
                        killTimer = handle;
                    }
                };
                const cleanupTimers = () => {
                    clearTimeout(timer);
                    if (killTimer) {
                        clearTimeout(killTimer);
                        killTimer = undefined;
                    }
                };
                const finishError = (err) => {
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
                child.stdout?.on("data", (chunk) => {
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
                child.stderr?.on("data", (chunk) => {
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
                        reject(new PgarborCliError(`pgarbor timed out after ${this.timeoutMs}ms`, {
                            kind: "timeout",
                            exitCode: code,
                            stderr,
                            stdout
                        }));
                        return;
                    }
                    if (overflowed) {
                        reject(new PgarborCliError("pgarbor output exceeded maxBuffer", {
                            kind: "max_buffer",
                            exitCode: code,
                            stderr,
                            stdout
                        }));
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
            (0, node_child_process_1.execFile)(this.binaryPath, args, {
                cwd: this.cwd,
                env: this.env,
                encoding: "utf8",
                timeout: this.timeoutMs,
                killSignal: "SIGKILL",
                maxBuffer: this.maxBufferBytes,
                shell: false,
                windowsHide: true
            }, (error, stdout, stderr) => {
                const exitCode = typeof error?.code === "number" ? error.code : error ? null : 0;
                if (error && !allowNonZero) {
                    reject(parseCliError(stderr, stdout, error.message, exitCode));
                    return;
                }
                resolve({ stdout, stderr, exitCode });
            });
        });
    }
    async status(dbPath) {
        const res = await this.runRaw(buildStatusArgs(dbPath));
        return parseStatus(res.stdout);
    }
    async branchList(dbPath, options = {}) {
        const res = await this.runRaw(buildBranchListArgs(dbPath, options));
        return parseBranchList(res.stdout);
    }
    async branchCreate(dbPath, name, options = {}) {
        const res = await this.runRaw(buildBranchCreateArgs(dbPath, name, options));
        return parseBranchCreate(res.stdout);
    }
    async branchDelete(dbPath, name, options = {}) {
        const res = await this.runRaw(buildBranchDeleteArgs(dbPath, name, options));
        return parseBranchDelete(res.stdout);
    }
    async branchDiff(dbPath, name, options = {}) {
        const res = await this.runRaw(buildBranchDiffArgs(dbPath, name, options));
        return parseBranchDiff(res.stdout);
    }
    async diffSql(dbPath, name, options = {}) {
        const res = await this.runRaw(buildDiffSqlArgs(dbPath, name, options));
        return parseDiffSql(res.stdout);
    }
    async branchUrl(dbPath, name, options = {}) {
        const res = await this.runRaw(buildBranchUrlArgs(dbPath, name, options));
        return parseBranchUrl(res.stdout);
    }
    async branchLink(dbPath, branch, handlePath, options = {}) {
        const res = await this.runRaw(buildBranchLinkArgs(dbPath, branch, handlePath, options));
        return parseBranchLink(res.stdout);
    }
    async execSql(dbPath, sql, options = {}) {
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
    async migrateCheck(dbPath, sqlFile, options = {}) {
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
    async setupMcp(dbPath, client, options = {}) {
        const res = await this.runRaw(buildMcpSetupArgs(dbPath, client, options));
        return parseMcpSetup(res.stdout);
    }
}
exports.PgarborCli = PgarborCli;
