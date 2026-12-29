"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.PGARBOR_DIFF_SCHEME = void 0;
exports.buildDiffUriParts = buildDiffUriParts;
exports.parseDiffUriParts = parseDiffUriParts;
exports.formatBranchDiffText = formatBranchDiffText;
exports.formatDiffSqlText = formatDiffSqlText;
exports.createDiffContentProvider = createDiffContentProvider;
const node_url_1 = require("node:url");
exports.PGARBOR_DIFF_SCHEME = "pgarbor-diff";
function buildDiffUriParts(target) {
    const safeName = target.branch.replace(/[^A-Za-z0-9._-]/g, "_");
    const ext = target.kind === "sql" ? "sql" : "txt";
    const params = new node_url_1.URLSearchParams();
    params.set("db", target.dbPath);
    params.set("branch", target.branch);
    if (target.against) {
        params.set("against", target.against);
    }
    if (target.snapshot) {
        params.set("snapshot", target.snapshot);
    }
    return {
        path: `/${target.kind}/${safeName}.${ext}`,
        query: params.toString()
    };
}
function parseDiffUriParts(uriPath, query) {
    const params = new node_url_1.URLSearchParams(query);
    const dbPath = params.get("db");
    const branch = params.get("branch");
    if (!dbPath || !branch) {
        return null;
    }
    const kind = uriPath.startsWith("/sql/") ? "sql" : "schema";
    return {
        kind,
        dbPath,
        branch,
        against: params.get("against"),
        snapshot: params.get("snapshot")
    };
}
function formatBranchDiffText(report) {
    const baseLabel = report.against
        ? `branch "${report.against}"`
        : report.snapshot
            ? `snapshot "${report.snapshot}"`
            : "fork point";
    const lines = [
        `PGArbor Schema Diff: ${report.branch}`,
        `Base: ${baseLabel} (seq ${report.baseSeq}) -> Head: seq ${report.headSeq}`,
        ""
    ];
    if (report.schema.length === 0) {
        lines.push("No schema changes.");
        return lines.join("\n");
    }
    for (const change of report.schema) {
        const symbol = change.kind === "added" ? "+" : change.kind === "dropped" || change.kind === "removed" ? "-" : "~";
        lines.push(`${symbol} [${change.objectType}] ${change.name}`);
        for (const detail of change.details) {
            lines.push(`    ${detail}`);
        }
    }
    return lines.join("\n");
}
function formatDiffSqlText(report) {
    if (report.sql.trim().length > 0) {
        return report.sql;
    }
    const baseLabel = report.against
        ? `branch ${report.against}`
        : report.snapshot
            ? `snapshot ${report.snapshot}`
            : "fork point";
    const header = `-- PGArbor diff-sql\n-- branch: ${report.branch} (commit ${report.headSeq})\n-- base: ${baseLabel} (commit ${report.baseSeq})\n`;
    if (report.statements.length === 0) {
        return `${header}\n-- No DDL changes.\n`;
    }
    return `${header}\n${report.statements.join("\n")}\n`;
}
function createDiffContentProvider(vscode, cli) {
    const emitter = new vscode.EventEmitter();
    const provider = {
        onDidChange: emitter.event,
        async provideTextDocumentContent(uri) {
            const target = parseDiffUriParts(uri.path, uri.query);
            if (!target) {
                return "-- Invalid PGArbor diff URI.\n";
            }
            try {
                if (target.kind === "sql") {
                    const report = await cli.diffSql(target.dbPath, target.branch, {
                        against: target.against ?? undefined,
                        snapshot: target.snapshot ?? undefined
                    });
                    return formatDiffSqlText(report);
                }
                const report = await cli.branchDiff(target.dbPath, target.branch, {
                    against: target.against ?? undefined,
                    snapshot: target.snapshot ?? undefined
                });
                return formatBranchDiffText(report);
            }
            catch (error) {
                const message = error instanceof Error ? error.message : String(error);
                return `-- Failed to load PGArbor ${target.kind} diff for "${target.branch}":\n-- ${message}\n`;
            }
        }
    };
    return {
        provider,
        async openDiff(vs, target) {
            const parts = buildDiffUriParts(target);
            const uri = vs.Uri.from({
                scheme: exports.PGARBOR_DIFF_SCHEME,
                path: parts.path,
                query: parts.query
            });
            emitter.fire(uri);
            const doc = await vs.workspace.openTextDocument(uri);
            if (target.kind === "sql") {
                await vs.languages.setTextDocumentLanguage(doc, "sql");
            }
            await vs.window.showTextDocument(doc, { preview: true, viewColumn: 2 /* Beside/Two */ });
        },
        refresh(uri) {
            emitter.fire(uri);
        },
        dispose() {
            emitter.dispose();
        }
    };
}
