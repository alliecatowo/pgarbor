import * as fs from "node:fs";
import * as path from "node:path";
import type * as vscodeType from "vscode";
import type { BranchRecord } from "./pgarborCli";

export interface PgabranchHandle {
  readonly format: "pgabranch/1";
  readonly dbUuid: string;
  readonly branchId: string;
  readonly branchNameHint: string;
  readonly dbPathHint: string;
  readonly resolvedDbPath: string | null;
  readonly createdUnixMs: number | null;
  readonly crc32c: string | null;
}

export class PgabranchParseError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PgabranchParseError";
  }
}

export interface BranchQuickPickItem extends vscodeType.QuickPickItem {
  readonly branchName: string;
}

export function parsePgabranchContent(
  content: string,
  handlePath?: string
): PgabranchHandle {
  if (typeof content !== "string" || content.trim().length === 0) {
    throw new PgabranchParseError(".pgabranch file is empty");
  }
  let raw: unknown;
  try {
    raw = JSON.parse(content);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    throw new PgabranchParseError(`Invalid .pgabranch JSON: ${msg}`);
  }
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new PgabranchParseError(".pgabranch must contain a JSON object");
  }
  const obj = raw as Record<string, unknown>;
  if (obj.format !== "pgabranch/1") {
    throw new PgabranchParseError(
      `Unsupported .pgabranch format "${String(obj.format ?? "")}" (expected "pgabranch/1")`
    );
  }
  const branchNameHint = obj.branch_name_hint;
  if (typeof branchNameHint !== "string" || branchNameHint.length === 0 || branchNameHint.includes("\0")) {
    throw new PgabranchParseError(".pgabranch is missing a valid branch_name_hint");
  }
  const dbPathHint = obj.db_path_hint;
  if (typeof dbPathHint !== "string" || dbPathHint.length === 0 || dbPathHint.includes("\0")) {
    throw new PgabranchParseError(".pgabranch is missing a valid db_path_hint");
  }
  const dbUuid = typeof obj.db_uuid === "string" ? obj.db_uuid : "";
  const branchId = typeof obj.branch_id === "string" ? obj.branch_id : "";
  const createdUnixMs =
    typeof obj.created_unix_ms === "number" && Number.isFinite(obj.created_unix_ms)
      ? obj.created_unix_ms
      : null;
  const crc32c = typeof obj.crc32c === "string" ? obj.crc32c : null;
  const resolvedDbPath = handlePath
    ? path.isAbsolute(dbPathHint)
      ? dbPathHint
      : path.resolve(path.dirname(handlePath), dbPathHint)
    : null;

  return {
    format: "pgabranch/1",
    dbUuid,
    branchId,
    branchNameHint,
    dbPathHint,
    resolvedDbPath,
    createdUnixMs,
    crc32c
  };
}

export function tryReadPgabranchFile(handlePath: string): PgabranchHandle | null {
  try {
    const content = fs.readFileSync(handlePath, "utf8");
    return parsePgabranchContent(content, handlePath);
  } catch {
    return null;
  }
}

export function formatStatusBarText(branchName: string | null): string {
  if (!branchName || branchName.trim().length === 0) {
    return "$(git-branch) PGArbor: (no branch)";
  }
  return `$(git-branch) PGArbor: ${branchName}`;
}

export function buildBranchQuickPickItems(
  branches: readonly BranchRecord[],
  activeBranch: string | null
): BranchQuickPickItem[] {
  const active = branches.filter((b) => b.state !== "deleted");
  active.sort((a, b) => {
    if (activeBranch !== null && (a.name === activeBranch) !== (b.name === activeBranch)) {
      return a.name === activeBranch ? -1 : 1;
    }
    if (a.isDefault !== b.isDefault) {
      return a.isDefault ? -1 : 1;
    }
    return a.name.localeCompare(b.name);
  });

  return active.map((branch) => {
    const isCurrent = activeBranch !== null && branch.name === activeBranch;
    const tags: string[] = [];
    if (isCurrent) {
      tags.push("active");
    }
    if (branch.isProtected) {
      tags.push("protected");
    }
    tags.push(`seq ${branch.headSeq}`);
    return {
      label: `${branch.name}${branch.isDefault ? " *" : ""}`,
      description: tags.join(" · "),
      detail: branch.parent ? `parent: ${branch.parent}` : "root branch",
      picked: isCurrent,
      branchName: branch.name
    };
  });
}

export interface StatusBarController {
  readonly item: vscodeType.StatusBarItem;
  update(branchName: string | null, dbPath: string | null): void;
  dispose(): void;
}

export function createStatusBarController(vscode: typeof vscodeType): StatusBarController {
  const item = vscode.window.createStatusBarItem(1 /* Left */, 100);
  item.command = "pgarbor.switchBranch";
  item.text = formatStatusBarText(null);
  item.tooltip = "PGArbor active branch (click to switch)";
  item.show();

  return {
    item,
    update(branchName: string | null, dbPath: string | null): void {
      item.text = formatStatusBarText(branchName);
      item.tooltip = dbPath
        ? `PGArbor: ${branchName ?? "(no branch)"}\nDatabase: ${dbPath}\nClick to switch branch`
        : "PGArbor active branch (click to switch)";
      item.show();
    },
    dispose(): void {
      item.dispose();
    }
  };
}
