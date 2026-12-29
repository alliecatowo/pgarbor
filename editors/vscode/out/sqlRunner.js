"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.escapeHtml = escapeHtml;
exports.splitSqlStatements = splitSqlStatements;
exports.detectStatementHazards = detectStatementHazards;
exports.detectSqlCodeLenses = detectSqlCodeLenses;
exports.formatExecResultsAsText = formatExecResultsAsText;
exports.formatExecResultsAsHtml = formatExecResultsAsHtml;
exports.formatMigrateCheckAsText = formatMigrateCheckAsText;
exports.formatMigrateCheckAsHtml = formatMigrateCheckAsHtml;
exports.createSqlCodeLensProvider = createSqlCodeLensProvider;
function escapeHtml(value) {
    return value
        .replaceAll("&", "&amp;")
        .replaceAll("<", "&lt;")
        .replaceAll(">", "&gt;")
        .replaceAll('"', "&quot;")
        .replaceAll("'", "&#39;");
}
function matchDollarQuoteTag(text, index) {
    if (text[index] !== "$") {
        return null;
    }
    const rest = text.slice(index);
    const match = /^\$(?:[\p{L}_\u{80}-\u{10FFFF}][\p{L}\p{N}_\u{80}-\u{10FFFF}]*)?\$/u.exec(rest);
    return match ? match[0] : null;
}
function isPrevIdentChar(text, index) {
    if (index <= 0) {
        return false;
    }
    const low = text.charCodeAt(index - 1);
    let cp;
    if (low >= 0xDC00 && low <= 0xDFFF && index >= 2) {
        const high = text.charCodeAt(index - 2);
        if (high >= 0xD800 && high <= 0xDBFF) {
            cp = text.codePointAt(index - 2);
        }
    }
    if (cp === undefined) {
        cp = text.codePointAt(index - 1);
    }
    return cp !== undefined && /[\p{L}\p{N}_$\u{80}-\u{10FFFF}]/u.test(String.fromCodePoint(cp));
}
function findStringContinuation(text, from) {
    let k = from;
    let sawNewline = false;
    while (k < text.length) {
        const c = text[k];
        if (c === "\n" || c === "\r") {
            sawNewline = true;
            k += 1;
        }
        else if (c === " " || c === "\t" || c === "\v" || c === "\f") {
            k += 1;
        }
        else if (c === "-" && text[k + 1] === "-") {
            k += 2;
            while (k < text.length && text[k] !== "\n" && text[k] !== "\r") {
                k += 1;
            }
        }
        else if (c === "'") {
            return sawNewline ? k : -1;
        }
        else {
            return -1;
        }
    }
    return -1;
}
function splitSqlStatements(sql) {
    const spans = [];
    let line = 0;
    let col = 0;
    let startIdx = -1;
    let startLine = 0;
    let startCol = 0;
    let lastNonWsIdx = -1;
    let lastNonWsLine = 0;
    let lastNonWsCol = 0;
    let inSingleStart = false;
    let escapeSingle = false;
    let inDouble = false;
    let inLineComment = false;
    let blockCommentDepth = 0;
    let dollarTag = null;
    const advance = (count) => {
        for (let k = 0; k < count; k += 1) {
            if (sql[i] === "\n" || (sql[i] === "\r" && sql[i + 1] !== "\n")) {
                line += 1;
                col = 0;
            }
            else {
                col += 1;
            }
            i += 1;
        }
    };
    const markToken = (idx, tokenLine, tokenCol) => {
        if (startIdx === -1) {
            startIdx = idx;
            startLine = tokenLine;
            startCol = tokenCol;
        }
        lastNonWsIdx = idx + 1;
        lastNonWsLine = tokenLine;
        lastNonWsCol = tokenCol + 1;
    };
    let i = 0;
    while (i < sql.length) {
        const ch = sql[i];
        const next = sql[i + 1];
        if (inLineComment) {
            if (ch === "\n" || ch === "\r") {
                inLineComment = false;
            }
            advance(1);
            continue;
        }
        if (blockCommentDepth > 0) {
            if (ch === "/" && next === "*") {
                blockCommentDepth += 1;
                advance(2);
            }
            else if (ch === "*" && next === "/") {
                blockCommentDepth -= 1;
                advance(2);
            }
            else {
                advance(1);
            }
            continue;
        }
        if (dollarTag !== null) {
            if (sql.startsWith(dollarTag, i)) {
                const len = dollarTag.length;
                for (let k = 0; k < len; k += 1) {
                    markToken(i, line, col);
                    advance(1);
                }
                dollarTag = null;
            }
            else {
                if (ch !== " " && ch !== "\t" && ch !== "\r" && ch !== "\n") {
                    markToken(i, line, col);
                }
                advance(1);
            }
            continue;
        }
        if (inSingleStart) {
            markToken(i, line, col);
            if (escapeSingle && ch === "\\" && i + 1 < sql.length) {
                advance(1);
                markToken(i, line, col);
                advance(1);
            }
            else if (ch === "'" && next === "'") {
                advance(1);
                markToken(i, line, col);
                advance(1);
            }
            else if (ch === "'") {
                const contQuote = escapeSingle ? findStringContinuation(sql, i + 1) : -1;
                if (contQuote !== -1) {
                    advance(1);
                    while (i <= contQuote) {
                        if (sql[i] !== " " && sql[i] !== "\t" && sql[i] !== "\r" && sql[i] !== "\n") {
                            markToken(i, line, col);
                        }
                        advance(1);
                    }
                }
                else {
                    inSingleStart = false;
                    escapeSingle = false;
                    advance(1);
                }
            }
            else {
                advance(1);
            }
            continue;
        }
        if (inDouble) {
            markToken(i, line, col);
            if (ch === '"' && next === '"') {
                advance(1);
                markToken(i, line, col);
                advance(1);
            }
            else if (ch === '"') {
                inDouble = false;
                advance(1);
            }
            else {
                advance(1);
            }
            continue;
        }
        if (ch === "-" && next === "-") {
            inLineComment = true;
            advance(2);
            continue;
        }
        if (ch === "/" && next === "*") {
            blockCommentDepth = 1;
            advance(2);
            continue;
        }
        if ((ch === "E" || ch === "e") && next === "'" && !isPrevIdentChar(sql, i)) {
            inSingleStart = true;
            escapeSingle = true;
            markToken(i, line, col);
            advance(1);
            markToken(i, line, col);
            advance(1);
            continue;
        }
        if (ch === "'") {
            inSingleStart = true;
            escapeSingle = false;
            markToken(i, line, col);
            advance(1);
            continue;
        }
        if (ch === '"') {
            inDouble = true;
            markToken(i, line, col);
            advance(1);
            continue;
        }
        if (ch === "$") {
            const tag = matchDollarQuoteTag(sql, i);
            if (tag !== null) {
                dollarTag = tag;
                for (let k = 0; k < tag.length; k += 1) {
                    markToken(i, line, col);
                    advance(1);
                }
                continue;
            }
        }
        if (ch === ";") {
            if (startIdx !== -1 && lastNonWsIdx > startIdx) {
                spans.push({
                    sql: `${sql.slice(startIdx, lastNonWsIdx).trim()};`,
                    startLine,
                    startColumn: startCol,
                    endLine: lastNonWsLine,
                    endColumn: lastNonWsCol
                });
            }
            startIdx = -1;
            lastNonWsIdx = -1;
            advance(1);
            continue;
        }
        if (ch !== " " && ch !== "\t" && ch !== "\r" && ch !== "\n") {
            markToken(i, line, col);
        }
        advance(1);
    }
    if (startIdx !== -1 && lastNonWsIdx > startIdx) {
        spans.push({
            sql: sql.slice(startIdx, lastNonWsIdx).trim(),
            startLine,
            startColumn: startCol,
            endLine: lastNonWsLine,
            endColumn: lastNonWsCol
        });
    }
    return spans;
}
function stripStringsAndComments(sql) {
    let out = "";
    let i = 0;
    let inSingle = false;
    let escapeSingle = false;
    let inDouble = false;
    let inLineComment = false;
    let blockDepth = 0;
    let dollarTag = null;
    while (i < sql.length) {
        const ch = sql[i];
        const next = sql[i + 1];
        if (inLineComment) {
            if (ch === "\n" || ch === "\r") {
                inLineComment = false;
                out += ch;
            }
            else {
                out += " ";
            }
            i += 1;
            continue;
        }
        if (blockDepth > 0) {
            if (ch === "/" && next === "*") {
                blockDepth += 1;
                out += "  ";
                i += 2;
            }
            else if (ch === "*" && next === "/") {
                blockDepth -= 1;
                out += "  ";
                i += 2;
            }
            else {
                out += ch === "\n" || ch === "\r" ? ch : " ";
                i += 1;
            }
            continue;
        }
        if (dollarTag !== null) {
            if (sql.startsWith(dollarTag, i)) {
                out += " ".repeat(dollarTag.length);
                i += dollarTag.length;
                dollarTag = null;
            }
            else {
                out += ch === "\n" || ch === "\r" ? ch : " ";
                i += 1;
            }
            continue;
        }
        if (inSingle) {
            if (escapeSingle && ch === "\\" && i + 1 < sql.length) {
                out += next === "\n" || next === "\r" ? ` ${next}` : "  ";
                i += 2;
            }
            else if (ch === "'" && next === "'") {
                out += "  ";
                i += 2;
            }
            else if (ch === "'") {
                const contQuote = escapeSingle ? findStringContinuation(sql, i + 1) : -1;
                if (contQuote !== -1) {
                    out += " ";
                    i += 1;
                    while (i <= contQuote) {
                        out += sql[i] === "\n" || sql[i] === "\r" ? sql[i] : " ";
                        i += 1;
                    }
                }
                else {
                    inSingle = false;
                    escapeSingle = false;
                    out += " ";
                    i += 1;
                }
            }
            else {
                out += ch === "\n" || ch === "\r" ? ch : " ";
                i += 1;
            }
            continue;
        }
        if (inDouble) {
            if (ch === '"' && next === '"') {
                out += "  ";
                i += 2;
            }
            else if (ch === '"') {
                inDouble = false;
                out += " ";
                i += 1;
            }
            else {
                out += ch === "\n" || ch === "\r" ? ch : " ";
                i += 1;
            }
            continue;
        }
        if (ch === "-" && next === "-") {
            inLineComment = true;
            out += "  ";
            i += 2;
            continue;
        }
        if (ch === "/" && next === "*") {
            blockDepth = 1;
            out += "  ";
            i += 2;
            continue;
        }
        if ((ch === "E" || ch === "e") && next === "'" && !isPrevIdentChar(sql, i)) {
            inSingle = true;
            escapeSingle = true;
            out += "  ";
            i += 2;
            continue;
        }
        if (ch === "'") {
            inSingle = true;
            escapeSingle = false;
            out += " ";
            i += 1;
            continue;
        }
        if (ch === '"') {
            inDouble = true;
            out += " ";
            i += 1;
            continue;
        }
        if (ch === "$") {
            const tag = matchDollarQuoteTag(sql, i);
            if (tag !== null) {
                dollarTag = tag;
                out += " ".repeat(tag.length);
                i += tag.length;
                continue;
            }
        }
        out += ch;
        i += 1;
    }
    return out;
}
function classifyStatementKind(normalized) {
    const patterns = [
        [/^CREATE\s+(?:TEMP(?:ORARY)?\s+|UNLOGGED\s+)?TABLE\b/, "CREATE TABLE"],
        [/^ALTER\s+TABLE\b/, "ALTER TABLE"],
        [/^DROP\s+TABLE\b/, "DROP TABLE"],
        [/^CREATE\s+(?:UNIQUE\s+)?INDEX\b/, "CREATE INDEX"],
        [/^DROP\s+INDEX\b/, "DROP INDEX"],
        [/^TRUNCATE\b/, "TRUNCATE"],
        [/^CREATE\s+(?:OR\s+REPLACE\s+)?VIEW\b/, "CREATE VIEW"],
        [/^CREATE\s+(?:OR\s+REPLACE\s+)?FUNCTION\b/, "CREATE FUNCTION"],
        [/^CREATE\s+SCHEMA\b/, "CREATE SCHEMA"],
        [/^DROP\s+SCHEMA\b/, "DROP SCHEMA"],
        [/^SELECT\b/, "SELECT"],
        [/^WITH\b/, "WITH"],
        [/^INSERT\b/, "INSERT"],
        [/^UPDATE\b/, "UPDATE"],
        [/^DELETE\b/, "DELETE"],
        [/^EXPLAIN\b/, "EXPLAIN"],
        [/^BEGIN\b/, "BEGIN"],
        [/^COMMIT\b/, "COMMIT"],
        [/^ROLLBACK\b/, "ROLLBACK"]
    ];
    for (const [re, kind] of patterns) {
        if (re.test(normalized)) {
            return kind;
        }
    }
    const firstWord = /^[A-Z_]+/.exec(normalized)?.[0];
    return firstWord ?? "SQL";
}
function splitTopLevelCommas(text) {
    const parts = [];
    let depth = 0;
    let start = 0;
    for (let i = 0; i < text.length; i += 1) {
        const ch = text[i];
        if (ch === "(") {
            depth += 1;
        }
        else if (ch === ")" && depth > 0) {
            depth -= 1;
        }
        else if (ch === "," && depth === 0) {
            parts.push(text.slice(start, i));
            start = i + 1;
        }
    }
    parts.push(text.slice(start));
    return parts;
}
function hasTopLevelWhere(normalized) {
    let depth = 0;
    for (let i = 0; i < normalized.length; i += 1) {
        const ch = normalized[i];
        if (ch === "(") {
            depth += 1;
        }
        else if (ch === ")" && depth > 0) {
            depth -= 1;
        }
        else if (depth === 0 && normalized.startsWith("WHERE", i)) {
            const before = i > 0 ? normalized[i - 1] : " ";
            const after = i + 5 < normalized.length ? normalized[i + 5] : " ";
            if (!/[A-Z0-9_$]/.test(before) && !/[A-Z0-9_$]/.test(after)) {
                return true;
            }
        }
    }
    return false;
}
function detectStatementHazards(statementSql) {
    const normalized = stripStringsAndComments(statementSql).replace(/\s+/g, " ").trim().toUpperCase();
    const hazards = [];
    if (/^DROP\s+TABLE\b/.test(normalized)) {
        hazards.push({
            severity: "high",
            rule: "drop_table",
            message: "DROP TABLE causes destructive data loss"
        });
    }
    if (/^TRUNCATE\b/.test(normalized)) {
        hazards.push({
            severity: "high",
            rule: "truncate_table",
            message: "TRUNCATE removes all rows and takes ACCESS EXCLUSIVE lock"
        });
    }
    if (/^ALTER\s+TABLE\b/.test(normalized)) {
        if (/\bADD\s+(?:COLUMN\s+)?(?!CONSTRAINT\b|PRIMARY\b|UNIQUE\b|FOREIGN\b|CHECK\b|EXCLUDE\b).*?\bNOT\s+NULL\b/.test(normalized)) {
            const clauses = splitTopLevelCommas(normalized);
            for (const clause of clauses) {
                if (/\bADD\s+(?:COLUMN\s+)?/.test(clause) && /\bNOT\s+NULL\b/.test(clause) && !/\bDEFAULT\b/.test(clause)) {
                    hazards.push({
                        severity: "high",
                        rule: "add_column_not_null_no_default",
                        message: "ADD COLUMN ... NOT NULL without DEFAULT fails on populated tables"
                    });
                    break;
                }
            }
        }
        if (/\bDROP\s+(?:COLUMN\s+)(?:IF\s+EXISTS\s+)?\S+/.test(normalized) || /\bDROP\s+(?!CONSTRAINT\b|DEFAULT\b|NOT\s+NULL\b|IDENTITY\b|EXPRESSION\b)\S+/.test(normalized)) {
            hazards.push({
                severity: "high",
                rule: "drop_column",
                message: "DROP COLUMN removes data and can break older queries"
            });
        }
        if (/\bALTER\s+(?:COLUMN\s+)?\S+\s+(?:SET\s+DATA\s+)?TYPE\b/.test(normalized)) {
            hazards.push({
                severity: "high",
                rule: "alter_column_type",
                message: "ALTER COLUMN TYPE may rewrite the table under an exclusive lock"
            });
        }
    }
    if (/^CREATE\s+(?:UNIQUE\s+)?INDEX\b/.test(normalized) && !/\bCONCURRENTLY\b/.test(normalized)) {
        hazards.push({
            severity: "medium",
            rule: "create_index_non_concurrent",
            message: "CREATE INDEX without CONCURRENTLY blocks concurrent writes"
        });
    }
    if (/^DROP\s+INDEX\b/.test(normalized) && !/\bCONCURRENTLY\b/.test(normalized)) {
        hazards.push({
            severity: "medium",
            rule: "drop_index_non_concurrent",
            message: "DROP INDEX without CONCURRENTLY acquires an exclusive lock"
        });
    }
    if (/^UPDATE\b/.test(normalized) && !hasTopLevelWhere(normalized)) {
        hazards.push({
            severity: "medium",
            rule: "update_without_where",
            message: "UPDATE without WHERE modifies every row"
        });
    }
    if (/^DELETE\s+FROM\b/.test(normalized) && !hasTopLevelWhere(normalized)) {
        hazards.push({
            severity: "medium",
            rule: "delete_without_where",
            message: "DELETE without WHERE deletes every row"
        });
    }
    return hazards;
}
function detectSqlCodeLenses(sql) {
    const spans = splitSqlStatements(sql);
    const lenses = [];
    for (const span of spans) {
        const normalized = stripStringsAndComments(span.sql).replace(/\s+/g, " ").trim().toUpperCase();
        if (!normalized) {
            continue;
        }
        const kind = classifyStatementKind(normalized);
        const hazards = detectStatementHazards(span.sql);
        lenses.push({
            startLine: span.startLine,
            startColumn: span.startColumn,
            endLine: span.endLine,
            endColumn: span.endColumn,
            kind,
            title: `$(play) Run ${kind}`,
            commandId: "pgarbor.runSql",
            sql: span.sql,
            hazards
        });
        if (hazards.length > 0) {
            const top = hazards.find((h) => h.severity === "high") ?? hazards[0];
            lenses.push({
                startLine: span.startLine,
                startColumn: span.startColumn,
                endLine: span.endLine,
                endColumn: span.endColumn,
                kind,
                title: `$(warning) ${top.severity.toUpperCase()}: ${top.rule} — Check Migration`,
                commandId: "pgarbor.migrateCheck",
                sql: span.sql,
                hazards
            });
        }
    }
    return lenses;
}
function formatCell(value) {
    if (value === null || value === undefined) {
        return "NULL";
    }
    if (typeof value === "string") {
        return value;
    }
    if (typeof value === "number" || typeof value === "boolean") {
        return String(value);
    }
    try {
        return JSON.stringify(value);
    }
    catch {
        return String(value);
    }
}
function formatExecResultsAsText(report) {
    const lines = [`Branch: ${report.branch} (${report.ok ? "ok" : "error"})`];
    for (const stmt of report.statements) {
        lines.push("");
        lines.push(`-- Statement ${stmt.index}${stmt.tag ? ` (${stmt.tag})` : ""}`);
        if (stmt.columns && stmt.rows) {
            const headers = stmt.columns.map((c) => c.name);
            const grid = stmt.rows.map((row) => row.map(formatCell));
            const widths = headers.map((header, idx) => Math.max(header.length, ...grid.map((r) => (r[idx] ?? "").length)));
            lines.push(headers.map((h, idx) => h.padEnd(widths[idx])).join(" | "));
            lines.push(widths.map((w) => "-".repeat(w)).join("-+-"));
            for (const row of grid) {
                lines.push(row.map((cell, idx) => cell.padEnd(widths[idx])).join(" | "));
            }
            lines.push(`(${grid.length} row${grid.length === 1 ? "" : "s"})`);
        }
        else if (stmt.tag) {
            lines.push(stmt.tag);
        }
        for (const notice of stmt.notices) {
            lines.push(`NOTICE: ${notice}`);
        }
        if (stmt.error) {
            const code = stmt.error.sqlstate ? `[${stmt.error.sqlstate}] ` : "";
            lines.push(`ERROR: ${code}${stmt.error.message}`);
            if (stmt.error.detail) {
                lines.push(`DETAIL: ${stmt.error.detail}`);
            }
            if (stmt.error.hint) {
                lines.push(`HINT: ${stmt.error.hint}`);
            }
        }
    }
    return lines.join("\n");
}
function wrapHtmlPage(title, body) {
    return [
        "<!DOCTYPE html>",
        '<html lang="en">',
        "<head>",
        '<meta charset="utf-8">',
        '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\';">',
        `<title>${escapeHtml(title)}</title>`,
        "<style>",
        "body{font-family:var(--vscode-font-family,sans-serif);color:var(--vscode-foreground);background:var(--vscode-editor-background);padding:12px 16px;font-size:13px;}",
        "h2{margin:0 0 8px;font-size:15px;}",
        "h3{margin:16px 0 6px;font-size:13px;}",
        "table{border-collapse:collapse;margin:6px 0 10px;width:100%;}",
        "th,td{border:1px solid var(--vscode-panel-border,#444);padding:4px 8px;text-align:left;font-family:var(--vscode-editor-font-family,monospace);font-size:12px;}",
        "th{background:var(--vscode-editorWidget-background,rgba(128,128,128,0.12));}",
        ".null{opacity:0.6;font-style:italic;}",
        ".err{color:var(--vscode-errorForeground,#f48771);padding:6px 8px;border-left:3px solid var(--vscode-errorForeground,#f48771);margin:6px 0;}",
        ".warn{color:var(--vscode-editorWarning-foreground,#cca700);padding:4px 8px;border-left:3px solid var(--vscode-editorWarning-foreground,#cca700);margin:4px 0;}",
        ".ok{color:var(--vscode-testing-iconPassed,#73c991);}",
        ".meta{opacity:0.8;font-size:12px;}",
        "</style>",
        "</head>",
        `<body>${body}</body>`,
        "</html>"
    ].join("\n");
}
function formatExecResultsAsHtml(report) {
    const parts = [
        `<h2>PGArbor SQL — ${escapeHtml(report.branch)}</h2>`,
        `<p class="meta">Status: <strong class="${report.ok ? "ok" : "err"}">${report.ok ? "OK" : "ERROR"}</strong></p>`
    ];
    for (const stmt of report.statements) {
        parts.push(`<h3>Statement ${stmt.index}${stmt.tag ? ` — ${escapeHtml(stmt.tag)}` : ""}</h3>`);
        if (stmt.columns && stmt.rows) {
            parts.push("<table><thead><tr>");
            for (const col of stmt.columns) {
                parts.push(`<th>${escapeHtml(col.name)}</th>`);
            }
            parts.push("</tr></thead><tbody>");
            for (const row of stmt.rows) {
                parts.push("<tr>");
                for (const cell of row) {
                    if (cell === null || cell === undefined) {
                        parts.push('<td class="null">NULL</td>');
                    }
                    else {
                        parts.push(`<td>${escapeHtml(formatCell(cell))}</td>`);
                    }
                }
                parts.push("</tr>");
            }
            parts.push(`</tbody></table><p class="meta">${stmt.rows.length} row${stmt.rows.length === 1 ? "" : "s"}</p>`);
        }
        for (const notice of stmt.notices) {
            parts.push(`<div class="warn">NOTICE: ${escapeHtml(notice)}</div>`);
        }
        if (stmt.error) {
            const code = stmt.error.sqlstate ? `[${escapeHtml(stmt.error.sqlstate)}] ` : "";
            parts.push(`<div class="err">ERROR: ${code}${escapeHtml(stmt.error.message)}</div>`);
            if (stmt.error.detail) {
                parts.push(`<p class="meta">Detail: ${escapeHtml(stmt.error.detail)}</p>`);
            }
            if (stmt.error.hint) {
                parts.push(`<p class="meta">Hint: ${escapeHtml(stmt.error.hint)}</p>`);
            }
        }
    }
    return wrapHtmlPage(`PGArbor SQL (${report.branch})`, parts.join("\n"));
}
function formatMigrateCheckAsText(report) {
    const lines = [
        `Migration check on branch "${report.sourceBranch}": ${report.ok ? "PASS" : "FAIL"}`,
        `SQL ok: ${report.sqlOk ? "yes" : "no"} | High hazards: ${report.highHazards} | Medium hazards: ${report.mediumHazards}`
    ];
    if (report.error) {
        const code = report.error.sqlstate ? `[${report.error.sqlstate}] ` : "";
        lines.push(`ERROR: ${code}${report.error.message}`);
        if (report.failedStatement) {
            lines.push(`Failed statement: ${report.failedStatement}`);
        }
    }
    if (report.hazards.length > 0) {
        lines.push("", "Hazards:");
        for (const h of report.hazards) {
            lines.push(`- [${h.severity.toUpperCase()}] line ${h.line} (${h.rule}): ${h.message}`);
        }
    }
    if (report.schema.length > 0) {
        lines.push("", "Schema changes:");
        for (const change of report.schema) {
            const suffix = change.details.length > 0 ? ` (${change.details.join(", ")})` : "";
            lines.push(`- ${change.kind} ${change.objectType} ${change.name}${suffix}`);
        }
    }
    if (report.rowDeltas.length > 0) {
        lines.push("", "Row deltas:");
        for (const delta of report.rowDeltas) {
            lines.push(`- ${delta.table}: ${delta.before ?? "n/a"} -> ${delta.after ?? "n/a"} (delta: ${delta.delta ?? "n/a"})`);
        }
    }
    return lines.join("\n");
}
function formatMigrateCheckAsHtml(report) {
    const parts = [
        `<h2>Migration Check — ${escapeHtml(report.sourceBranch)}</h2>`,
        `<p class="meta">Result: <strong class="${report.ok ? "ok" : "err"}">${report.ok ? "PASS" : "FAIL"}</strong> · SQL: ${report.sqlOk ? "ok" : "failed"} · High hazards: ${report.highHazards} · Medium hazards: ${report.mediumHazards}</p>`
    ];
    if (report.error) {
        const code = report.error.sqlstate ? `[${escapeHtml(report.error.sqlstate)}] ` : "";
        parts.push(`<div class="err">ERROR: ${code}${escapeHtml(report.error.message)}</div>`);
        if (report.failedStatement) {
            parts.push(`<p class="meta">Failed statement: <code>${escapeHtml(report.failedStatement)}</code></p>`);
        }
    }
    if (report.hazards.length > 0) {
        parts.push("<h3>Hazards</h3><table><thead><tr><th>Severity</th><th>Line</th><th>Rule</th><th>Message</th></tr></thead><tbody>");
        for (const h of report.hazards) {
            parts.push(`<tr><td>${escapeHtml(h.severity.toUpperCase())}</td><td>${h.line}</td><td>${escapeHtml(h.rule)}</td><td>${escapeHtml(h.message)}</td></tr>`);
        }
        parts.push("</tbody></table>");
    }
    if (report.schema.length > 0) {
        parts.push("<h3>Schema Changes</h3><table><thead><tr><th>Kind</th><th>Type</th><th>Object</th><th>Details</th></tr></thead><tbody>");
        for (const c of report.schema) {
            parts.push(`<tr><td>${escapeHtml(c.kind)}</td><td>${escapeHtml(c.objectType)}</td><td>${escapeHtml(c.name)}</td><td>${escapeHtml(c.details.join(", "))}</td></tr>`);
        }
        parts.push("</tbody></table>");
    }
    if (report.rowDeltas.length > 0) {
        parts.push("<h3>Row Deltas</h3><table><thead><tr><th>Table</th><th>Before</th><th>After</th><th>Delta</th></tr></thead><tbody>");
        for (const d of report.rowDeltas) {
            parts.push(`<tr><td>${escapeHtml(d.table)}</td><td>${d.before ?? "n/a"}</td><td>${d.after ?? "n/a"}</td><td>${d.delta ?? "n/a"}</td></tr>`);
        }
        parts.push("</tbody></table>");
    }
    return wrapHtmlPage(`PGArbor Migrate Check (${report.sourceBranch})`, parts.join("\n"));
}
function createSqlCodeLensProvider(vscode) {
    return {
        provideCodeLenses(document) {
            const entries = detectSqlCodeLenses(document.getText());
            return entries.map((entry) => {
                const range = new vscode.Range(entry.startLine, entry.startColumn, entry.startLine, entry.startColumn);
                return new vscode.CodeLens(range, {
                    title: entry.title,
                    command: entry.commandId,
                    arguments: [entry.commandId === "pgarbor.runSql" ? entry.sql : document.uri]
                });
            });
        }
    };
}
