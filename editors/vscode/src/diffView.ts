import { URLSearchParams } from "node:url";
import type * as vscodeType from "vscode";
import type { BranchDiffReport, DiffSqlReport, PgarborCli } from "./pgarborCli";

export const PGARBOR_DIFF_SCHEME = "pgarbor-diff";

export type DiffViewKind = "schema" | "sql";

export interface DiffUriTarget {
  readonly kind: DiffViewKind;
  readonly dbPath: string;
  readonly branch: string;
  readonly against: string | null;
  readonly snapshot: string | null;
}

export function buildDiffUriParts(target: DiffUriTarget): { path: string; query: string } {
  const safeName = target.branch.replace(/[^A-Za-z0-9._-]/g, "_");
  const ext = target.kind === "sql" ? "sql" : "txt";
  const params = new URLSearchParams();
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

export function parseDiffUriParts(uriPath: string, query: string): DiffUriTarget | null {
  const params = new URLSearchParams(query);
  const dbPath = params.get("db");
  const branch = params.get("branch");
  if (!dbPath || !branch) {
    return null;
  }
  const kind: DiffViewKind = uriPath.startsWith("/sql/") ? "sql" : "schema";
  return {
    kind,
    dbPath,
    branch,
    against: params.get("against"),
    snapshot: params.get("snapshot")
  };
}

export function formatBranchDiffText(report: BranchDiffReport): string {
  const baseLabel = report.against
    ? `branch "${report.against}"`
    : report.snapshot
      ? `snapshot "${report.snapshot}"`
      : "fork point";
  const lines: string[] = [
    `PGArbor Schema Diff: ${report.branch}`,
    `Base: ${baseLabel} (seq ${report.baseSeq}) -> Head: seq ${report.headSeq}`,
    ""
  ];
  if (report.schema.length === 0) {
    lines.push("No schema changes.");
    return lines.join("\n");
  }
  for (const change of report.schema) {
    const symbol =
      change.kind === "added" ? "+" : change.kind === "dropped" || change.kind === "removed" ? "-" : "~";
    lines.push(`${symbol} [${change.objectType}] ${change.name}`);
    for (const detail of change.details) {
      lines.push(`    ${detail}`);
    }
  }
  return lines.join("\n");
}

export function formatDiffSqlText(report: DiffSqlReport): string {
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

export interface DiffContentController {
  readonly provider: vscodeType.TextDocumentContentProvider;
  openDiff(vscode: typeof vscodeType, target: DiffUriTarget): Promise<void>;
  refresh(uri: vscodeType.Uri): void;
  dispose(): void;
}

export function createDiffContentProvider(
  vscode: typeof vscodeType,
  cli: PgarborCli
): DiffContentController {
  const emitter = new vscode.EventEmitter<vscodeType.Uri>();

  const provider: vscodeType.TextDocumentContentProvider = {
    onDidChange: emitter.event,
    async provideTextDocumentContent(uri: vscodeType.Uri): Promise<string> {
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
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        return `-- Failed to load PGArbor ${target.kind} diff for "${target.branch}":\n-- ${message}\n`;
      }
    }
  };

  return {
    provider,
    async openDiff(vs: typeof vscodeType, target: DiffUriTarget): Promise<void> {
      const parts = buildDiffUriParts(target);
      const uri = vs.Uri.from({
        scheme: PGARBOR_DIFF_SCHEME,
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
    refresh(uri: vscodeType.Uri): void {
      emitter.fire(uri);
    },
    dispose(): void {
      emitter.dispose();
    }
  };
}
