"use strict";
var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));
var __setModuleDefault = (this && this.__setModuleDefault) || (Object.create ? (function(o, v) {
    Object.defineProperty(o, "default", { enumerable: true, value: v });
}) : function(o, v) {
    o["default"] = v;
});
var __importStar = (this && this.__importStar) || (function () {
    var ownKeys = function(o) {
        ownKeys = Object.getOwnPropertyNames || function (o) {
            var ar = [];
            for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k)) ar[ar.length] = k;
            return ar;
        };
        return ownKeys(o);
    };
    return function (mod) {
        if (mod && mod.__esModule) return mod;
        var result = {};
        if (mod != null) for (var k = ownKeys(mod), i = 0; i < k.length; i++) if (k[i] !== "default") __createBinding(result, mod, k[i]);
        __setModuleDefault(result, mod);
        return result;
    };
})();
Object.defineProperty(exports, "__esModule", { value: true });
exports.activate = activate;
exports.deactivate = deactivate;
const fs = __importStar(require("node:fs"));
const os = __importStar(require("node:os"));
const path = __importStar(require("node:path"));
const vscode = __importStar(require("vscode"));
const branchTree_1 = require("./branchTree");
const diffView_1 = require("./diffView");
const pgarborCli_1 = require("./pgarborCli");
const sqlRunner_1 = require("./sqlRunner");
const statusBar_1 = require("./statusBar");
let outputChannel;
function getWorkspaceRoot() {
    const folders = vscode.workspace.workspaceFolders;
    if (!folders || folders.length === 0) {
        return null;
    }
    return folders[0].uri.fsPath;
}
function resolveConfiguredPath(rawPath) {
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
function findFirstPgaFile(root, maxDepth = 2) {
    const skip = new Set(["node_modules", ".git", "target", ".claude"]);
    const queue = [{ dir: root, depth: 0 }];
    while (queue.length > 0) {
        const current = queue.shift();
        if (!current) {
            break;
        }
        let entries;
        try {
            entries = fs.readdirSync(current.dir, { withFileTypes: true });
        }
        catch {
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
function findPgabranchHandle(root) {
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
    }
    catch {
        return null;
    }
    return null;
}
function errorMessage(error) {
    if (error instanceof pgarborCli_1.PgarborCliError) {
        return error.hint ? `${error.message} (${error.hint})` : error.message;
    }
    return error instanceof Error ? error.message : String(error);
}
function reportError(context, error) {
    const msg = errorMessage(error);
    outputChannel?.appendLine(`[error] ${context}: ${msg}`);
    void vscode.window.showErrorMessage(`PGArbor ${context}: ${msg}`);
}
function extractBranchName(arg) {
    if (typeof arg === "string" && arg.length > 0) {
        return arg;
    }
    if (typeof arg === "object" && arg !== null && "branch" in arg) {
        const node = arg;
        if (node.branch && typeof node.branch.name === "string") {
            return node.branch.name;
        }
    }
    return null;
}
function activate(context) {
    const channel = vscode.window.createOutputChannel("PGArbor");
    outputChannel = channel;
    context.subscriptions.push(channel);
    const readBinaryPath = () => {
        const cfg = vscode.workspace.getConfiguration("pgarbor");
        return cfg.get("binaryPath", "pgarbor").trim() || "pgarbor";
    };
    const cli = new pgarborCli_1.PgarborCli({
        binaryPath: readBinaryPath(),
        cwd: getWorkspaceRoot() ?? undefined
    });
    let cachedActiveBranch = null;
    let cachedHandlePath = null;
    const syncHandleState = () => {
        const root = getWorkspaceRoot();
        const handlePath = findPgabranchHandle(root);
        cachedHandlePath = handlePath;
        if (handlePath) {
            const parsed = (0, statusBar_1.tryReadPgabranchFile)(handlePath);
            if (parsed) {
                cachedActiveBranch = parsed.branchNameHint;
                return { handlePath, dbPath: parsed.resolvedDbPath, branch: parsed.branchNameHint };
            }
        }
        return { handlePath, dbPath: null, branch: cachedActiveBranch };
    };
    const resolveDbPath = async () => {
        const cfg = vscode.workspace.getConfiguration("pgarbor");
        const configured = resolveConfiguredPath(cfg.get("dbPath", ""));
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
    const requireDbPath = async () => {
        const dbPath = await resolveDbPath();
        if (!dbPath) {
            void vscode.window.showWarningMessage("No PGArbor .pga database found. Set pgarbor.dbPath in settings.", { modal: false });
            return null;
        }
        return dbPath;
    };
    const statusBar = (0, statusBar_1.createStatusBarController)(vscode);
    context.subscriptions.push(statusBar);
    const updateStatusBar = async () => {
        const handle = syncHandleState();
        const dbPath = await resolveDbPath();
        statusBar.update(handle.branch, dbPath);
    };
    const treeController = (0, branchTree_1.createBranchTreeProvider)(vscode, {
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
    context.subscriptions.push(vscode.window.createTreeView("pgarbor.branches", {
        treeDataProvider: treeController.provider,
        showCollapseAll: true
    }));
    const diffController = (0, diffView_1.createDiffContentProvider)(vscode, cli);
    context.subscriptions.push(diffController);
    context.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(diffView_1.PGARBOR_DIFF_SCHEME, diffController.provider));
    context.subscriptions.push(vscode.languages.registerCodeLensProvider({ language: "sql" }, (0, sqlRunner_1.createSqlCodeLensProvider)(vscode)));
    const handleWatcher = vscode.workspace.createFileSystemWatcher("**/*.pgabranch");
    const dotHandleWatcher = vscode.workspace.createFileSystemWatcher("**/.pgabranch");
    const onHandleEvent = () => {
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
    context.subscriptions.push(vscode.workspace.onDidChangeConfiguration((e) => {
        if (e.affectsConfiguration("pgarbor.binaryPath")) {
            cli.setBinaryPath(readBinaryPath());
        }
        if (e.affectsConfiguration("pgarbor.binaryPath") || e.affectsConfiguration("pgarbor.dbPath")) {
            void updateStatusBar();
            treeController.refresh();
        }
    }));
    const pickBranch = async (dbPath, placeHolder) => {
        const report = await cli.branchList(dbPath);
        const items = (0, statusBar_1.buildBranchQuickPickItems)(report.branches, cachedActiveBranch);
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
    const register = (id, handler) => {
        context.subscriptions.push(vscode.commands.registerCommand(id, async (...args) => {
            try {
                await handler(...args);
            }
            catch (error) {
                reportError(id, error);
            }
        }));
    };
    register("pgarbor.refresh", async () => {
        await updateStatusBar();
        treeController.refresh();
    });
    register("pgarbor.createBranch", async (arg) => {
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
    register("pgarbor.switchBranch", async (arg) => {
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
    register("pgarbor.deleteBranch", async (arg) => {
        const dbPath = await requireDbPath();
        if (!dbPath) {
            return;
        }
        const branchName = extractBranchName(arg) ?? (await pickBranch(dbPath, "Select branch to delete"));
        if (!branchName) {
            return;
        }
        const confirmation = await vscode.window.showWarningMessage(`Delete PGArbor branch "${branchName}"? Data is retained for restore unless purged.`, { modal: true }, "Delete");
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
    register("pgarbor.diffBranch", async (arg) => {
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
    register("pgarbor.diffSql", async (arg) => {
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
    register("pgarbor.copyUrl", async (arg) => {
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
    const webviewPanels = new Map();
    const showWebviewPanel = (viewType, title, html) => {
        const existing = webviewPanels.get(viewType);
        if (existing) {
            existing.title = title;
            existing.webview.html = html;
            existing.reveal(2 /* ViewColumn.Two */);
            return;
        }
        const panel = vscode.window.createWebviewPanel(viewType, title, 2 /* ViewColumn.Two */, { enableScripts: false });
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
    register("pgarbor.runSql", async (arg) => {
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
        channel.appendLine((0, sqlRunner_1.formatExecResultsAsText)(report));
        showWebviewPanel("pgarbor.sqlResults", `PGArbor SQL (${report.branch})`, (0, sqlRunner_1.formatExecResultsAsHtml)(report));
        if (!report.ok) {
            channel.show(true);
        }
    });
    register("pgarbor.migrateCheck", async (arg) => {
        const dbPath = await requireDbPath();
        if (!dbPath) {
            return;
        }
        let sqlFile = null;
        let tempDir = null;
        let targetPath = null;
        if (arg && typeof arg === "object" && "fsPath" in arg && typeof arg.fsPath === "string") {
            targetPath = arg.fsPath;
        }
        const activeDoc = vscode.window.activeTextEditor?.document;
        const matchingDoc = targetPath
            ? vscode.workspace.textDocuments.find((doc) => doc.uri.fsPath === targetPath) ??
                (activeDoc?.uri.fsPath === targetPath ? activeDoc : undefined)
            : activeDoc;
        if (matchingDoc && (matchingDoc.isDirty || matchingDoc.isUntitled)) {
            sqlFile = null;
        }
        else if (targetPath) {
            sqlFile = targetPath;
        }
        else if (matchingDoc && !matchingDoc.isUntitled && !matchingDoc.isDirty) {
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
            channel.appendLine((0, sqlRunner_1.formatMigrateCheckAsText)(report));
            showWebviewPanel("pgarbor.migrateCheck", `PGArbor Migrate Check (${report.sourceBranch})`, (0, sqlRunner_1.formatMigrateCheckAsHtml)(report));
            if (!report.ok) {
                channel.show(true);
            }
        }
        finally {
            if (tempDir) {
                fs.rmSync(tempDir, { recursive: true, force: true });
            }
        }
    });
    register("pgarbor.showLspCommand", async () => {
        const cfg = vscode.workspace.getConfiguration("pgarbor");
        const enabled = cfg.get("lsp.enabled", true);
        if (!enabled) {
            void vscode.window.showInformationMessage("PGArbor SQL LSP is disabled (pgarbor.lsp.enabled = false).");
            return;
        }
        const dbPath = await resolveDbPath();
        const args = (0, pgarborCli_1.buildLspArgs)(dbPath, cachedActiveBranch);
        const fullCmd = [readBinaryPath(), ...args].map(pgarborCli_1.shellQuote).join(" ");
        await vscode.env.clipboard.writeText(fullCmd);
        channel.appendLine(`[lsp] ${fullCmd}`);
        void vscode.window.showInformationMessage(`Copied PGArbor LSP command: ${fullCmd}`);
    });
    register("pgarbor.setupMcp", async () => {
        const dbPath = await requireDbPath();
        if (!dbPath) {
            return;
        }
        const clientPick = await vscode.window.showQuickPick(pgarborCli_1.MCP_CLIENTS.map((client) => ({
            label: client,
            description: `Generate PGArbor MCP configuration for ${client}`
        })), { placeHolder: "Select MCP client to configure" });
        if (!clientPick) {
            return;
        }
        const actionPick = await vscode.window.showQuickPick([
            { label: "Preview", description: "Open generated MCP config in an editor tab" },
            { label: "Write Config", description: "Write directly using pgarbor mcp --setup --write" }
        ], { placeHolder: `How should PGArbor apply the ${clientPick.label} MCP config?` });
        if (!actionPick) {
            return;
        }
        const client = clientPick.label;
        const write = actionPick.label === "Write Config";
        const report = await cli.setupMcp(dbPath, client, {
            branch: cachedActiveBranch ?? undefined,
            write
        });
        if (write) {
            const paths = report.entries.map((e) => e.path).filter(Boolean).join(", ");
            void vscode.window.showInformationMessage(`Wrote PGArbor MCP config for ${client}${paths ? `: ${paths}` : ""}.`);
            return;
        }
        const content = report.entries.length === 1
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
function deactivate() {
    outputChannel = undefined;
}
