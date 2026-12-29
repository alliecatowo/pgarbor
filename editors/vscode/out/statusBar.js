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
exports.PgabranchParseError = void 0;
exports.parsePgabranchContent = parsePgabranchContent;
exports.tryReadPgabranchFile = tryReadPgabranchFile;
exports.formatStatusBarText = formatStatusBarText;
exports.buildBranchQuickPickItems = buildBranchQuickPickItems;
exports.createStatusBarController = createStatusBarController;
const fs = __importStar(require("node:fs"));
const path = __importStar(require("node:path"));
class PgabranchParseError extends Error {
    constructor(message) {
        super(message);
        this.name = "PgabranchParseError";
    }
}
exports.PgabranchParseError = PgabranchParseError;
function parsePgabranchContent(content, handlePath) {
    if (typeof content !== "string" || content.trim().length === 0) {
        throw new PgabranchParseError(".pgabranch file is empty");
    }
    let raw;
    try {
        raw = JSON.parse(content);
    }
    catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        throw new PgabranchParseError(`Invalid .pgabranch JSON: ${msg}`);
    }
    if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
        throw new PgabranchParseError(".pgabranch must contain a JSON object");
    }
    const obj = raw;
    if (obj.format !== "pgabranch/1") {
        throw new PgabranchParseError(`Unsupported .pgabranch format "${String(obj.format ?? "")}" (expected "pgabranch/1")`);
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
    const createdUnixMs = typeof obj.created_unix_ms === "number" && Number.isFinite(obj.created_unix_ms)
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
function tryReadPgabranchFile(handlePath) {
    try {
        const content = fs.readFileSync(handlePath, "utf8");
        return parsePgabranchContent(content, handlePath);
    }
    catch {
        return null;
    }
}
function formatStatusBarText(branchName) {
    if (!branchName || branchName.trim().length === 0) {
        return "$(git-branch) PGArbor: (no branch)";
    }
    return `$(git-branch) PGArbor: ${branchName}`;
}
function buildBranchQuickPickItems(branches, activeBranch) {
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
        const tags = [];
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
function createStatusBarController(vscode) {
    const item = vscode.window.createStatusBarItem(1 /* Left */, 100);
    item.command = "pgarbor.switchBranch";
    item.text = formatStatusBarText(null);
    item.tooltip = "PGArbor active branch (click to switch)";
    item.show();
    return {
        item,
        update(branchName, dbPath) {
            item.text = formatStatusBarText(branchName);
            item.tooltip = dbPath
                ? `PGArbor: ${branchName ?? "(no branch)"}\nDatabase: ${dbPath}\nClick to switch branch`
                : "PGArbor active branch (click to switch)";
            item.show();
        },
        dispose() {
            item.dispose();
        }
    };
}
