import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import * as vscode from "vscode";
import { createBranchTreeProvider, type BranchTreeNode } from "./branchTree";
import { createDiffContentProvider, PGARBOR_DIFF_SCHEME } from "./diffView";
import { buildLspArgs, MCP_CLIENTS, PgarborCli, PgarborCliError, shellQuote, type McpClient } from "./pgarborCli";
import {
  createSqlCodeLensProvider,
  formatExecResultsAsHtml,
  formatExecResultsAsText,
  formatMigrateCheckAsHtml,
  formatMigrateCheckAsText
} from "./sqlRunner";
import {
  buildBranchQuickPickItems,
  createStatusBarController,
  tryReadPgabranchFile
} from "./statusBar";

let outputChannel: vscode.OutputChannel | undefined;

function getWorkspaceRoot(): string | null {
  const folders = vscode.workspace.workspaceFolders;
  if (!folders || folders.length === 0) {
    return null;
  }
  return folders[0].uri.fsPath;
}

function resolveConfiguredPath(rawPath: string): string {
  const trimmed = rawPath.trim();
  if (!trimmed) {
    return "";
  }
  if (path.isAbsolute(trimmed)) {
    return trimmed;
  }
  const root = getWorkspaceRoot();
  return root ? path.resolve(root, trimmed) : path.resolve(trimmed);
}

function findFirstPgaFile(root: string, maxDepth = 2): string | null {
  const skip = new Set(["node_modules", ".git", "target", ".claude"]);
  const queue: { dir: string; depth: number }[] = [{ dir: root, depth: 0 }];
  while (queue.length > 0) {
    const current = queue.shift();
    if (!current) {
      break;
    }
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(current.dir, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      const fullPath = path.join(current.dir, entry.name);
      if (entry.isFile() && entry.name.endsWith(".pga")) {
        return fullPath;
      }
      if (entry.isDirectory() && current.depth < maxDepth && !skip.has(entry.name)) {
        queue.push({ dir: fullPath, depth: current.depth + 1 });
      }
    }
  }
  return null;
}

function findPgabranchHandle(root: string | null): string | null {
  if (!root) {
    return null;
  }
  const direct = path.join(root, ".pgabranch");
  if (fs.existsSync(direct)) {
    return direct;
  }
  try {
    for (const entry of fs.readdirSync(root, { withFileTypes: true })) {
      if (entry.isFile() && entry.name.endsWith(".pgabranch")) {
        return path.join(root, entry.name);
      }
    }
  } catch {
    return null;
  }
  return null;
}

function errorMessage(error: unknown): string {
  if (error instanceof PgarborCliError) {
    return error.hint ? `${error.message} (${error.hint})` : error.message;
  }
  return error instanceof Error ? error.message : String(error);
}

function reportError(context: string, error: unknown): void {
  const msg = errorMessage(error);
  outputChannel?.appendLine(`[error] ${context}: ${msg}`);
  void vscode.window.showErrorMessage(`PGArbor ${context}: ${msg}`);
}

function extractBranchName(arg: unknown): string | null {
  if (typeof arg === "string" && arg.length > 0) {
    return arg;
  }
  if (typeof arg === "object" && arg !== null && "branch" in arg) {
    const node = arg as BranchTreeNode;
    if (node.branch && typeof node.branch.name === "string") {
      return node.branch.name;
    }
  }
  return null;
}

export function activate(context: vscode.ExtensionContext): void {
  const channel = vscode.window.createOutputChannel("PGArbor");
  outputChannel = channel;
  context.subscriptions.push(channel);

  const readBinaryPath = (): string => {
    const cfg = vscode.workspace.getConfiguration("pgarbor");
    return cfg.get<string>("binaryPath", "pgarbor").trim() || "pgarbor";
  };

  const cli = new PgarborCli({
    binaryPath: readBinaryPath(),
    cwd: getWorkspaceRoot() ?? undefined
  });

  let cachedActiveBranch: string | null = null;
  let cachedHandlePath: string | null = null;

  const syncHandleState = (): { handlePath: string | null; dbPath: string | null; branch: string | null } => {
    const root = getWorkspaceRoot();
    const handlePath = findPgabranchHandle(root);
    cachedHandlePath = handlePath;
    if (handlePath) {
      const parsed = tryReadPgabranchFile(handlePath);
      if (parsed) {
        cachedActiveBranch = parsed.branchNameHint;
        return { handlePath, dbPath: parsed.resolvedDbPath, branch: parsed.branchNameHint };
      }
    }
    return { handlePath, dbPath: null, branch: cachedActiveBranch };
  };

  const resolveDbPath = async (): Promise<string | null> => {
    const cfg = vscode.workspace.getConfiguration("pgarbor");
    const configured = resolveConfiguredPath(cfg.get<string>("dbPath", ""));
    if (configured) {
      return configured;
    }
    const handle = syncHandleState();
    if (handle.dbPath && fs.existsSync(handle.dbPath)) {
      return handle.dbPath;
    }
    const root = getWorkspaceRoot();
    if (root) {
      const found = findFirstPgaFile(root);
      if (found) {
        return found;
      }
    }
    return null;
  };

  const requireDbPath = async (): Promise<string | null> => {
    const dbPath = await resolveDbPath();
    if (!dbPath) {
      void vscode.window.showWarningMessage(
        "No PGArbor .pga database found. Set pgarbor.dbPath in settings.",
        { modal: false }
      );
      return null;
    }
    return dbPath;
  };

  const statusBar = createStatusBarController(vscode);
  context.subscriptions.push(statusBar);

  const updateStatusBar = async (): Promise<void> => {
    const handle = syncHandleState();
    const dbPath = await resolveDbPath();
    statusBar.update(handle.branch, dbPath);
  };

  const treeController = createBranchTreeProvider(vscode, {
    cli,
    getDbPath: resolveDbPath,
    getActiveBranch: () => cachedActiveBranch,
    onBranchesLoaded: (branches, dbPath) => {
      if (!cachedActiveBranch) {
        const def = branches.find((b) => b.isDefault);
        if (def) {
          cachedActiveBranch = def.name;
        }
      }
      statusBar.update(cachedActiveBranch, dbPath);
    },
    onError: (err) => {
      channel.appendLine(`[error] refresh branches: ${errorMessage(err)}`);
    }
  });
  context.subscriptions.push(treeController);
  context.subscriptions.push(
    vscode.window.createTreeView("pgarbor.branches", {
      treeDataProvider: treeController.provider,
      showCollapseAll: true
    })
  );

  const diffController = createDiffContentProvider(vscode, cli);
  context.subscriptions.push(diffController);
  context.subscriptions.push(
    vscode.workspace.registerTextDocumentContentProvider(PGARBOR_DIFF_SCHEME, diffController.provider)
  );

  context.subscriptions.push(
    vscode.languages.registerCodeLensProvider({ language: "sql" }, createSqlCodeLensProvider(vscode))
  );

  const handleWatcher = vscode.workspace.createFileSystemWatcher("**/*.pgabranch");
  const dotHandleWatcher = vscode.workspace.createFileSystemWatcher("**/.pgabranch");
  const onHandleEvent = (): void => {
    void updateStatusBar();
    treeController.refresh();
  };
  handleWatcher.onDidCreate(onHandleEvent);
  handleWatcher.onDidChange(onHandleEvent);
  handleWatcher.onDidDelete(onHandleEvent);
  dotHandleWatcher.onDidCreate(onHandleEvent);
  dotHandleWatcher.onDidChange(onHandleEvent);
  dotHandleWatcher.onDidDelete(onHandleEvent);
  context.subscriptions.push(handleWatcher, dotHandleWatcher);

  context.subscriptions.push(
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (e.affectsConfiguration("pgarbor.binaryPath")) {
        cli.setBinaryPath(readBinaryPath());
      }
      if (e.affectsConfiguration("pgarbor.binaryPath") || e.affectsConfiguration("pgarbor.dbPath")) {
        void updateStatusBar();
        treeController.refresh();
      }
    })
  );

  const pickBranch = async (dbPath: string, placeHolder: string): Promise<string | null> => {
    const report = await cli.branchList(dbPath);
    const items = buildBranchQuickPickItems(report.branches, cachedActiveBranch);
    if (items.length === 0) {
      void vscode.window.showInformationMessage("No active PGArbor branches found.");
      return null;
    }
    const picked = await vscode.window.showQuickPick(items, {
      placeHolder,
      matchOnDescription: true,
      matchOnDetail: true
    });
    return picked?.branchName ?? null;
  };

  const register = (id: string, handler: (...args: unknown[]) => unknown): void => {
    context.subscriptions.push(
      vscode.commands.registerCommand(id, async (...args: unknown[]) => {
        try {
          await handler(...args);
        } catch (error) {
          reportError(id, error);
        }
      })
    );
  };

  register("pgarbor.refresh", async () => {
    await updateStatusBar();
    treeController.refresh();
  });

  register("pgarbor.createBranch", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const name = await vscode.window.showInputBox({
      title: "PGArbor: Create Branch",
      prompt: "Enter the name for the new branch",
      placeHolder: "feature/my-change",
      validateInput: (val) => (val.trim().length === 0 ? "Branch name is required" : undefined)
    });
    if (!name) {
      return;
    }
    const fromHint = extractBranchName(arg) ?? cachedActiveBranch ?? undefined;
    const from = await pickBranch(dbPath, `Source branch (cancel to use default${fromHint ? ` / ${fromHint}` : ""})`);
    const created = await cli.branchCreate(dbPath, name.trim(), {
      from: from ?? fromHint
    });
    channel.appendLine(`Created branch "${created.name}" from "${created.parent ?? "root"}"`);
    void vscode.window.showInformationMessage(`Created PGArbor branch "${created.name}".`);
    treeController.refresh();
  });

  register("pgarbor.switchBranch", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const branchName = extractBranchName(arg) ?? (await pickBranch(dbPath, "Switch active PGArbor branch"));
    if (!branchName) {
      return;
    }
    const root = getWorkspaceRoot();
    const targetHandle = cachedHandlePath ?? (root ? path.join(root, ".pgabranch") : null);
    if (targetHandle) {
      await cli.branchLink(dbPath, branchName, targetHandle, { overwrite: true });
      cachedHandlePath = targetHandle;
    }
    cachedActiveBranch = branchName;
    statusBar.update(branchName, dbPath);
    treeController.refresh();
    void vscode.window.showInformationMessage(`Switched PGArbor branch to "${branchName}".`);
  });

  register("pgarbor.deleteBranch", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const branchName = extractBranchName(arg) ?? (await pickBranch(dbPath, "Select branch to delete"));
    if (!branchName) {
      return;
    }
    const confirmation = await vscode.window.showWarningMessage(
      `Delete PGArbor branch "${branchName}"? Data is retained for restore unless purged.`,
      { modal: true },
      "Delete"
    );
    if (confirmation !== "Delete") {
      return;
    }
    await cli.branchDelete(dbPath, branchName);
    if (cachedActiveBranch === branchName) {
      cachedActiveBranch = null;
    }
    await updateStatusBar();
    treeController.refresh();
    void vscode.window.showInformationMessage(`Deleted PGArbor branch "${branchName}".`);
  });

  register("pgarbor.diffBranch", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const branchName = extractBranchName(arg) ?? cachedActiveBranch ?? (await pickBranch(dbPath, "Select branch to diff"));
    if (!branchName) {
      return;
    }
    await diffController.openDiff(vscode, {
      kind: "schema",
      dbPath,
      branch: branchName,
      against: null,
      snapshot: null
    });
  });

  register("pgarbor.diffSql", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const branchName = extractBranchName(arg) ?? cachedActiveBranch ?? (await pickBranch(dbPath, "Select branch for diff SQL"));
    if (!branchName) {
      return;
    }
    await diffController.openDiff(vscode, {
      kind: "sql",
      dbPath,
      branch: branchName,
      against: null,
      snapshot: null
    });
  });

  register("pgarbor.copyUrl", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const branchName = extractBranchName(arg) ?? cachedActiveBranch ?? (await pickBranch(dbPath, "Select branch to copy URL"));
    if (!branchName) {
      return;
    }
    const report = await cli.branchUrl(dbPath, branchName);
    await vscode.env.clipboard.writeText(report.url);
    void vscode.window.showInformationMessage(`Copied connection URL for "${branchName}".`);
  });

  const webviewPanels = new Map<string, vscode.WebviewPanel>();
  const showWebviewPanel = (viewType: string, title: string, html: string): void => {
    const existing = webviewPanels.get(viewType);
    if (existing) {
      existing.title = title;
      existing.webview.html = html;
      existing.reveal(2 /* ViewColumn.Two */);
      return;
    }
    const panel = vscode.window.createWebviewPanel(
      viewType,
      title,
      2 /* ViewColumn.Two */,
      { enableScripts: false }
    );
    webviewPanels.set(viewType, panel);
    panel.onDidDispose(() => {
      if (webviewPanels.get(viewType) === panel) {
        webviewPanels.delete(viewType);
      }
    });
    panel.webview.html = html;
  };
  context.subscriptions.push({
    dispose: () => {
      for (const panel of webviewPanels.values()) {
        panel.dispose();
      }
      webviewPanels.clear();
    }
  });

  register("pgarbor.runSql", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    let sql = typeof arg === "string" ? arg : "";
    if (!sql) {
      const editor = vscode.window.activeTextEditor;
      if (!editor) {
        void vscode.window.showWarningMessage("Open a SQL file or select SQL text to run.", { modal: false });
        return;
      }
      sql = !editor.selection.isEmpty
        ? editor.document.getText(editor.selection)
        : editor.document.getText();
    }
    if (!sql.trim()) {
      void vscode.window.showWarningMessage("No SQL text to execute.", { modal: false });
      return;
    }
    const branch = cachedActiveBranch ?? undefined;
    const report = await cli.execSql(dbPath, sql, { branch, format: "json" });
    channel.clear();
    channel.appendLine(formatExecResultsAsText(report));
    showWebviewPanel(
      "pgarbor.sqlResults",
      `PGArbor SQL (${report.branch})`,
      formatExecResultsAsHtml(report)
    );
    if (!report.ok) {
      channel.show(true);
    }
  });

  register("pgarbor.migrateCheck", async (arg: unknown) => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    let sqlFile: string | null = null;
    let tempDir: string | null = null;
    let targetPath: string | null = null;

    if (arg && typeof arg === "object" && "fsPath" in arg && typeof (arg as vscode.Uri).fsPath === "string") {
      targetPath = (arg as vscode.Uri).fsPath;
    }
    const activeDoc = vscode.window.activeTextEditor?.document;
    const matchingDoc = targetPath
      ? vscode.workspace.textDocuments.find((doc) => doc.uri.fsPath === targetPath) ??
        (activeDoc?.uri.fsPath === targetPath ? activeDoc : undefined)
      : activeDoc;

    if (matchingDoc && (matchingDoc.isDirty || matchingDoc.isUntitled)) {
      sqlFile = null;
    } else if (targetPath) {
      sqlFile = targetPath;
    } else if (matchingDoc && !matchingDoc.isUntitled && !matchingDoc.isDirty) {
      sqlFile = matchingDoc.uri.fsPath;
    }
    try {
      if (!sqlFile) {
        if (!matchingDoc) {
          void vscode.window.showWarningMessage("Open a SQL migration file to check.", { modal: false });
          return;
        }
        tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "pgarbor-migrate-"));
        sqlFile = path.join(tempDir, "migration.sql");
        fs.writeFileSync(sqlFile, matchingDoc.getText(), "utf8");
      }
      const report = await cli.migrateCheck(dbPath, sqlFile, {
        branch: cachedActiveBranch ?? undefined
      });
      channel.clear();
      channel.appendLine(formatMigrateCheckAsText(report));
      showWebviewPanel(
        "pgarbor.migrateCheck",
        `PGArbor Migrate Check (${report.sourceBranch})`,
        formatMigrateCheckAsHtml(report)
      );
      if (!report.ok) {
        channel.show(true);
      }
    } finally {
      if (tempDir) {
        fs.rmSync(tempDir, { recursive: true, force: true });
      }
    }
  });

  register("pgarbor.showLspCommand", async () => {
    const cfg = vscode.workspace.getConfiguration("pgarbor");
    const enabled = cfg.get<boolean>("lsp.enabled", true);
    if (!enabled) {
      void vscode.window.showInformationMessage("PGArbor SQL LSP is disabled (pgarbor.lsp.enabled = false).");
      return;
    }
    const dbPath = await resolveDbPath();
    const args = buildLspArgs(dbPath, cachedActiveBranch);
    const fullCmd = [readBinaryPath(), ...args].map(shellQuote).join(" ");
    await vscode.env.clipboard.writeText(fullCmd);
    channel.appendLine(`[lsp] ${fullCmd}`);
    void vscode.window.showInformationMessage(`Copied PGArbor LSP command: ${fullCmd}`);
  });

  register("pgarbor.setupMcp", async () => {
    const dbPath = await requireDbPath();
    if (!dbPath) {
      return;
    }
    const clientPick = await vscode.window.showQuickPick(
      MCP_CLIENTS.map((client) => ({
        label: client,
        description: `Generate PGArbor MCP configuration for ${client}`
      })),
      { placeHolder: "Select MCP client to configure" }
    );
    if (!clientPick) {
      return;
    }
    const actionPick = await vscode.window.showQuickPick(
      [
        { label: "Preview", description: "Open generated MCP config in an editor tab" },
        { label: "Write Config", description: "Write directly using pgarbor mcp --setup --write" }
      ],
      { placeHolder: `How should PGArbor apply the ${clientPick.label} MCP config?` }
    );
    if (!actionPick) {
      return;
    }
    const client = clientPick.label as McpClient;
    const write = actionPick.label === "Write Config";
    const report = await cli.setupMcp(dbPath, client, {
      branch: cachedActiveBranch ?? undefined,
      write
    });
    if (write) {
      const paths = report.entries.map((e) => e.path).filter(Boolean).join(", ");
      void vscode.window.showInformationMessage(
        `Wrote PGArbor MCP config for ${client}${paths ? `: ${paths}` : ""}.`
      );
      return;
    }
    const content =
      report.entries.length === 1
        ? report.entries[0].content
        : report.entries.map((e) => `// ${e.client}: ${e.path}\n${e.content}`).join("\n");
    const doc = await vscode.workspace.openTextDocument({
      content,
      language: report.entries.length === 1 && report.entries[0].format === "toml" ? "toml" : "json"
    });
    await vscode.window.showTextDocument(doc, { preview: true });
  });

  void updateStatusBar();
}

export function deactivate(): void {
  outputChannel = undefined;
}
